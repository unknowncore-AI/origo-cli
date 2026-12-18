"""Durable multi-material interpretations; Harness owns every model Run."""
from copy import deepcopy
import json

from ..database import local_path
from ..storage.sql import json_array_length, json_int, json_text
from ..ttcs._runs import RunBindings
from ._storage import encoded, identity, normalize_scope, operation_lock, scope_filter
from .client import UniverseConflict, UniverseNotFound
from .overview import _ref
from . import synthesis_prompt as language
from . import synthesis_sources as sources
from .synthesis_coverage import interpretation_manifest, reading_manifest
from .synthesis_publication import publish as publish_record


TERMINAL = {"ready", "partial", "unavailable", "cancelled"}


class SynthesisService:
    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db
        self.root = local_path(knowledge.state_path).parent / "knowledge-syntheses"

    def prepare(self, materials, *, question, scope, operation_id, spec, request_context=None, previous_ref=None,
                model_event_cursor=None):
        scope = normalize_scope(scope)
        if not isinstance(question, str) or not question.strip() or not isinstance(operation_id, str) or not operation_id.strip():
            raise ValueError("An explicit synthesis question and operation_id are required")
        if not isinstance(materials, list) or not materials:
            raise ValueError("Select material versions to synthesize")
        selected = []
        for item in materials:
            if (not isinstance(item, dict) or set(item) - {"material_ref", "representation_ref", "overview_ref"}
                    or not {"material_ref", "representation_ref"}.issubset(item)):
                raise ValueError("Each selected material needs exact material/representation refs and optional overview_ref")
            selected.append({name: _ref(item[name]) for name in ("material_ref", "representation_ref", "overview_ref")
                             if name in item or name != "overview_ref"})
        if len({encoded([item["material_ref"], item["representation_ref"]]) for item in selected}) != len(selected):
            raise ValueError("Select each material/representation version pair once")
        if normalize_scope(spec["scope"]) != scope or not spec.get("budget_group_id"):
            raise ValueError("Synthesis uses its caller's bound scope and existing shared budget_group_id")
        request = {"version": language.VERSION, "prompt_revision": language.PROMPT_REVISION,
                   "materials": selected, "question": question,
                   "spec": deepcopy(spec), "request_context": deepcopy(request_context),
                   "previous_ref": _ref(previous_ref) if previous_ref else None}
        key = identity([scope, operation_id])
        cache = identity([scope, {name: value for name, value in request.items() if name != "spec"}])
        with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
            row = self.db.execute("SELECT request_json FROM knowledge_syntheses WHERE key=:key", {"key": key}).fetchone()
            if row:
                saved = json.loads(row[0])
                request["version"] = saved.get("version", 1)
                # A replay keeps the original request identity, including legacy
                # requests from before prompt revisions were recorded.
                if "prompt_revision" in saved:
                    request["prompt_revision"] = saved["prompt_revision"]
                else:
                    request.pop("prompt_revision")
            if row and row[0] != encoded(request):
                raise UniverseConflict("conflict", "Synthesis operation already has different inputs")
            self.db.execute("""INSERT INTO knowledge_syntheses(key,scope_json,operation_id,request_json,cache_key,model_event_cursor)
                VALUES(:key,:scope,:operation,:request,:cache,:cursor) ON CONFLICT(key) DO NOTHING""",
                dict(key=key, scope=encoded(scope), operation=operation_id, request=encoded(request),
                     cache=cache, cursor=model_event_cursor))
        return self.get(operation_id, scope=scope)

    def _row(self, operation_id, scope):
        row = self.db.execute("SELECT * FROM knowledge_syntheses WHERE key=:key",
                              {"key": identity([normalize_scope(scope), operation_id])}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        return dict(row)

    def _stages(self, key):
        return [dict(row) for row in self.db.execute("""SELECT stage_id,level,position,kind,run_id,
            CASE WHEN output_json IS NULL THEN 0 ELSE 1 END AS processed,
            output_ref_json,error_json,source_run_ids_json FROM knowledge_synthesis_stages
            WHERE task_key=:key ORDER BY level,position""", {"key": key})]

    def _frontier(self, key, level):
        return self.db.execute("""SELECT stage_id,output_json,output_ref_json,inputs_json
            FROM knowledge_synthesis_stages WHERE task_key=:key AND level=:level ORDER BY position""",
            {"key": key, "level": level}).fetchall()

    def get(self, operation_id, *, scope):
        from .control_state import HELD, reading_state
        row = self._row(operation_id, scope)
        request = json.loads(row["request_json"])
        result = json.loads(row["result_json"]) if row["result_json"] else {}
        manifest = json.loads(row["manifest_json"]) if row["manifest_json"] else {}
        status, result, manifest = self._published_result(row, request, result, manifest)
        if result.get("synthesis_ref"):
            from .synthesis_view import files
            bindings = files(self.knowledge, request)
            view = bindings.lookup(result["synthesis_ref"], view="synthesis") if bindings else None
            if view:
                result["synthesis_file"] = view
        stages = self.db.execute("""SELECT run_id,level,output_ref_json,
            CASE WHEN output_json IS NULL THEN 0 ELSE 1 END AS processed,
            CASE WHEN output_ref_json IS NULL THEN 0 ELSE 1 END AS complete
            FROM knowledge_synthesis_stages WHERE task_key=:key ORDER BY level,position""", {"key": row["key"]}).fetchall()
        if not result.get("synthesis_ref"):
            manifest = reading_manifest(self.db, row["key"], request, manifest, stages)
            if result.get("coverage") is not None:
                result["coverage"] = self._coverage(request, manifest, result["coverage"]["synthesis_complete"])
        if row["status"] in {"partial", "cancelled"} and not result.get("synthesis_ref"):
            result["part_refs"] = [json.loads(stage["output_ref_json"]) for stage in stages if stage["output_ref_json"]]
        control = reading_state(self.knowledge, "synthesis", row["key"])
        return {"operation_id": operation_id, "scope": json.loads(row["scope_json"]), "status": status,
                "phase": row["phase"], "run_ids": [stage["run_id"] for stage in stages if stage["run_id"]],
                "source_jobs": [] if result.get("reused") else sources.jobs(self.knowledge, request, operation_id),
                "completed_stages": sum(stage["complete"] for stage in stages), "total_stages": len(stages),
                "synthesis_ref": None, "summary": None, "coverage": None, "errors": [],
                "materials": manifest.get("materials", []), **result,
                "question": request["question"], "session_id": request["spec"]["domain"].get("session_id"),
                **({"status": control, "waiting_reason": "user_" + control}
                   if control in HELD and row["status"] != "ready" else {})}

    def list(self, *, scope, before=None, limit=50):
        """Page persisted requests without loading RunSpecs, sources or views."""
        scope = normalize_scope(scope)
        if type(limit) is not int or not 1 <= limit <= 200 or (
                before is not None and (type(before) is not int or before < 1)):
            raise ValueError("limit must be 1..200 and before a positive cursor")
        where, values = scope_filter(self.db.dialect, "s.scope_json", scope, exact_scope=self.knowledge.exact_scope)
        if before is not None:
            where += " AND s.rowid<:before"
            values["before"] = before
        legacy = (f"COALESCE({json_int(self.db.dialect, 's.request_json', 'version')},1)<2 "
                  "AND s.phase='published' AND s.status IN ('ready','partial')")
        rows = self.db.execute(f"""SELECT s.rowid AS cursor,s.operation_id,s.scope_json,s.status,s.phase,
            {json_text(self.db.dialect, 's.request_json', 'question')} AS question,
            {json_text(self.db.dialect, 's.request_json', 'spec', 'domain', 'session_id')} AS session_id,
            {json_array_length(self.db.dialect, 's.request_json', 'materials')} AS selected_materials,
            {json_text(self.db.dialect, 's.result_json', 'synthesis_ref')} AS synthesis_ref,
            CASE WHEN {legacy} THEN {json_text(self.db.dialect, 's.request_json', 'materials')}
                ELSE NULL END AS legacy_selection,
            CASE WHEN {legacy} THEN {json_text(self.db.dialect, 's.manifest_json', 'materials')}
                ELSE NULL END AS legacy_materials,
            CASE WHEN {legacy} THEN {json_text(self.db.dialect, 's.result_json', 'coverage')}
                ELSE NULL END AS legacy_coverage
            FROM knowledge_syntheses s WHERE {where} ORDER BY s.rowid DESC LIMIT :limit""",
            {**values, "limit": limit + 1}).fetchall()
        items = [{"cursor": row["cursor"], "operation_id": row["operation_id"],
                  "scope": json.loads(row["scope_json"]), "status": row["status"], "phase": row["phase"],
                  "question": row["question"], "session_id": row["session_id"],
                  "selected_materials": row["selected_materials"],
                  "synthesis_ref": json.loads(row["synthesis_ref"]) if row["synthesis_ref"] else None}
                 for row in rows[:limit]]
        for item, row in zip(items, rows):
            if row["legacy_selection"]:
                item["status"] = self._published_result(row,
                    {"version": 1, "materials": json.loads(row["legacy_selection"])},
                    {"synthesis_ref": item["synthesis_ref"], "coverage": json.loads(row["legacy_coverage"] or "{}")},
                    {"materials": json.loads(row["legacy_materials"] or "[]")})[0]
        return {"items": items, "next_before": items[-1]["cursor"] if len(rows) > limit else None}

    @classmethod
    def _published_result(cls, row, request, result, manifest):
        status = row["status"]
        if (request.get("version", 1) >= 2 or row["phase"] != "published" or status not in {"ready", "partial"}
                or not result.get("synthesis_ref") or (result.get("coverage") or {}).get("synthesis_complete") is not True):
            return status, result, manifest
        materials = manifest.get("materials", [])
        selected = request.get("materials", [])
        if not materials or len(materials) != len(selected) or any(
                not {"id", "material_ref", "representation_ref", "overview_ref", "status", "coverage"} <= item.keys()
                or item["material_ref"] != source.get("material_ref")
                or item["representation_ref"] != source.get("representation_ref")
                or item["status"] not in {"ready", "partial", "failed", "cancelled", "unavailable"}
                for item, source in zip(materials, selected)):
            return status, result, manifest
        manifest = interpretation_manifest(manifest)
        coverage = cls._coverage(request, manifest, True)
        return ("ready" if coverage["status"] == "complete" else "partial",
                {**result, "coverage": coverage, "materials": manifest["materials"]}, manifest)

    def pending(self):
        from .control_state import reading_state_sql
        return [{"operation_id": row[0], "scope": json.loads(row[1])} for row in self.db.execute(
            f"""SELECT operation_id,scope_json FROM knowledge_syntheses t
               WHERE status IN ('pending','running','waiting','paused')
                 AND {reading_state_sql(self.db.dialect, 'synthesis')}='active' ORDER BY rowid""")]

    def _update(self, key, status, phase, result=None, *, manifest=None):
        with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
            self.db.execute("""UPDATE knowledge_syntheses SET status=:status,phase=:phase,result_json=:result,
                manifest_json=COALESCE(:manifest,manifest_json) WHERE key=:key""",
                dict(key=key, status=status, phase=phase, result=encoded(result) if result is not None else None,
                     manifest=encoded(manifest) if manifest is not None else None))

    @staticmethod
    def _owner(key, stage):
        return "knowledge-synthesis:" + key + ":" + stage["stage_id"]

    def resume(self, operation_id, *, scope):
        from .control_state import reading_state
        row = self._row(operation_id, scope)
        if row["status"] in TERMINAL:
            from .synthesis_view import retain
            request = json.loads(row["request_json"])
            result = json.loads(row["result_json"]) if row["result_json"] else {}
            status, projected, _ = self._published_result(row, request, result, json.loads(row["manifest_json"] or "{}"))
            retained = retain(self.knowledge, request, scope, projected)
            if retained != result or status != row["status"]:
                self._update(row["key"], status, row["phase"], retained)
            return self.get(operation_id, scope=scope)
        key = row["key"]
        with operation_lock(self.knowledge.state_path, self.root / (key + ".lock"), "knowledge-synthesis", key) as check:
            row = self._row(operation_id, scope)
            if reading_state(self.knowledge, "synthesis", row["key"]) != "active":
                return self.get(operation_id, scope=scope)
            if row["status"] in TERMINAL:
                return self.get(operation_id, scope=scope)
            request = json.loads(row["request_json"])
            if row["manifest_json"] is None:
                reused = self.db.execute("""SELECT result_json,manifest_json FROM knowledge_syntheses
                    WHERE cache_key=:cache AND status='ready' AND phase='published'
                    ORDER BY rowid LIMIT 1""", {"cache": row["cache_key"]}).fetchone()
                if reused:
                    result = {**json.loads(reused[0]), "reused": True}
                    check()
                    manifest = json.loads(reused["manifest_json"])
                    if "part_refs" not in manifest:
                        manifest["part_refs"] = [part["ref"] for part in sources.record(
                            self.knowledge, request, result["synthesis_ref"])[1]["parts"]]
                    from .synthesis_view import retain
                    result = retain(self.knowledge, request, scope, result)
                    self._update(key, "ready" if result["coverage"]["status"] == "complete" else "partial", "published", result,
                                 manifest=manifest)
                    return self.get(operation_id, scope=scope)
                if json.loads(row["result_json"] or "{}").get("waiting_reason") == "source_overviews":
                    progress = self.get(operation_id, scope=scope)
                    if any(job["status"] not in sources.OVERVIEW_TERMINAL for job in progress["source_jobs"]):
                        return progress
                try:
                    manifest, inputs = sources.prepare(self.knowledge, request, operation_id)
                    if manifest is None:
                        self._update(key, "waiting", "sources", {"waiting_reason": "source_overviews"})
                        return self.get(operation_id, scope=scope)
                    if request.get("version", 1) == 1 and not any(item["overview_ref"] for item in manifest["materials"]):
                        raise ValueError("No selected material has a readable interpretation")
                    streamed = request.get("version", 1) >= 2
                    kind, groups = language.partition(request, manifest["planning"], inputs,
                        retain=sources.retained if streamed else None)
                    if streamed:
                        sources.source_counts(manifest, groups)
                except (ValueError, UnicodeError, UniverseNotFound) as error:
                    check()
                    self._update(key, "unavailable", "sources", {"errors": [{"message": str(error)}]})
                    return self.get(operation_id, scope=scope)
                check()
                with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
                    self.db.execute("UPDATE knowledge_syntheses SET manifest_json=:manifest,phase='synthesis' WHERE key=:key",
                                    {"key": key, "manifest": encoded(manifest)})
                    self._save_stages(row, request, kind, 0, groups)
            else:
                manifest = json.loads(row["manifest_json"])
            stages = self._stages(key)
            manifest = reading_manifest(self.db, key, request, manifest, stages)
            for stage in stages:
                if stage["output_ref_json"] is None and stage["error_json"] is None:
                    self._advance(row, request, manifest, stage, check)
                    return self.get(operation_id, scope=scope)
            errors = [json.loads(stage["error_json"]) for stage in stages if stage["error_json"]]
            if errors:
                self._update(key, "partial", "synthesis", {"errors": errors, "coverage": self._coverage(request, manifest, False)})
            elif stages[-1]["kind"] == "final":
                self._publish(row, request, manifest, stages, check)
            else:
                level = stages[-1]["level"]
                frontier = self._frontier(key, level)
                inputs = [{"id": stage["stage_id"], "basis": "synthesis_part",
                           "scope": json.loads(row["scope_json"]),
                           "source_ref": json.loads(stage["output_ref_json"]), "text": stage["output_json"]} for stage in frontier]
                try:
                    kind, groups = language.partition(request, manifest["planning"], inputs)
                    prior_size = sum(sources.input_size(json.loads(stage["inputs_json"])) for stage in frontier)
                    if kind != "final" and sources.input_size(inputs) >= prior_size:
                        raise ValueError("Completed interpretations do not fit a joint input and did not reduce its size; all parts remain readable")
                except ValueError as error:
                    self._update(key, "partial", "synthesis", {"errors": [{"message": str(error)}],
                        "coverage": self._coverage(request, manifest, False),
                        "part_refs": [json.loads(stage["output_ref_json"]) for stage in frontier]})
                else:
                    check()
                    with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
                        self._save_stages(row, request, kind, level + 1, groups)
                    self._update(key, "pending", "synthesis")
        return self.get(operation_id, scope=scope)

    @staticmethod
    def _stage_cache(row, request, kind, inputs):
        return identity([json.loads(row["scope_json"]), request.get("version", 1), request["question"],
                         request["request_context"], kind, inputs, {"prompt_revision": language.PROMPT_REVISION}])

    def _save_stages(self, row, request, kind, level, groups):
        for position, inputs in enumerate(groups):
            inputs = sources.retained(inputs)
            stage_id = f"{kind}:{level}:{position}"
            cache = self._stage_cache(row, request, kind, inputs)
            self.db.execute("""INSERT INTO knowledge_synthesis_stages
                (task_key,stage_id,kind,level,position,inputs_json,cache_key)
                VALUES(:key,:id,:kind,:level,:position,:inputs,:cache)
                ON CONFLICT(task_key,stage_id) DO NOTHING""",
                dict(key=row["key"], id=stage_id, kind=kind, level=level, position=position, inputs=encoded(inputs), cache=cache))

    def _bindings(self):
        def before_create(owner, branch_id, spec):
            if self.knowledge.on_run_prepared is not None:
                self.knowledge.on_run_prepared(spec, "Knowledge")
        return RunBindings(self.knowledge.state_path, self.knowledge.gateway, before_create=before_create)

    def _advance(self, row, request, manifest, stage, check):
        from .execution import model_preparation, register_reading
        stage = dict(self.db.execute("""SELECT * FROM knowledge_synthesis_stages
            WHERE task_key=:key AND stage_id=:id""", {"key": row["key"], "id": stage["stage_id"]}).fetchone())
        key, inputs = row["key"], json.loads(stage["inputs_json"])
        if stage["output_json"] is not None:
            self._publish_stage(row, request, stage, check)
            return
        cursor = lambda: self.db.execute("SELECT model_event_cursor FROM knowledge_syntheses WHERE key=:key",
                                        {"key": key}).fetchone()[0]
        if stage["run_id"] is None:
            # No RunSpec is frozen yet. Match reuse to the prompt that will
            # actually be admitted, even when this stage was planned pre-upgrade.
            cache = self._stage_cache(row, request, stage["kind"], inputs)
            cached = self.db.execute("""SELECT output_json,output_ref_json,source_run_ids_json
                FROM knowledge_synthesis_stages WHERE cache_key=:cache AND output_ref_json IS NOT NULL LIMIT 1""",
                {"cache": cache}).fetchone()
            if cached:
                check()
                with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
                    self.db.execute("""UPDATE knowledge_synthesis_stages SET output_json=:output,output_ref_json=:ref,
                        source_run_ids_json=:runs,cache_key=:cache WHERE task_key=:key AND stage_id=:id""",
                        dict(key=key, id=stage["stage_id"], output=cached["output_json"], ref=cached["output_ref_json"],
                             runs=cached["source_run_ids_json"], cache=cache))
                self._update(key, "pending", "synthesis")
                return
            inputs = sources.hydrate(self.knowledge, request, inputs)
            with model_preparation(self.knowledge, request, cursor) as selected:
                spec = self._prepare_stage(row, selected, manifest, stage, inputs, cache, check)
                register_reading(self.knowledge, spec, cursor)
            stage["run_id"] = spec["run_id"]
        else:
            spec = json.loads(self.db.execute("SELECT spec FROM auxiliary_runs WHERE run_id=:run",
                                             {"run": stage["run_id"]}).fetchone()[0])
            register_reading(self.knowledge, spec, cursor)
        def observe(branch_id, snapshot):
            from .execution import observe_tools
            current = observe_tools(self.knowledge, snapshot)
            snapshot.update(current)
            if self.knowledge.on_run_observed is not None:
                self.knowledge.on_run_observed(snapshot, "Knowledge")
        bindings = self._bindings()
        owner = self._owner(key, stage)
        observation_key = ",".join(name for name, callback in (
            ("tools", self.knowledge.on_run_tools), ("research", self.knowledge.on_run_observed)) if callback is not None)
        unchanged_waits = bindings.refresh(owner, on_snapshot=observe, observation_key=observation_key)
        snapshot = unchanged_waits.get(stage["run_id"])
        if snapshot is None:
            native = next(item for item in bindings.rows(owner) if item["run_id"] == stage["run_id"])
            snapshot, observed_cursor = json.loads(native["snapshot"]), native["cursor"]
        else:
            observed_cursor = snapshot["last_event_seq"]
        check()
        if snapshot["status"] not in {"completed", "cancelled", "failed"} or observed_cursor < snapshot["last_event_seq"]:
            status = snapshot["status"] if snapshot["status"] in {"paused", "waiting"} else "running"
            result = {"waiting_reason": snapshot.get("waiting_reason")}
            if (row["status"], row["phase"], row["result_json"]) != (status, "synthesis", encoded(result)):
                self._update(key, status, "synthesis", result)
            return
        try:
            if snapshot["status"] != "completed":
                raise ValueError("Native synthesis Run ended with " + snapshot["status"])
            output = language.decode(snapshot, inputs)
        except ValueError as error:
            detail = {"stage_id": stage["stage_id"], "run_id": stage["run_id"], "message": str(error)}
            with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
                self.db.execute("UPDATE knowledge_synthesis_stages SET error_json=:error WHERE task_key=:key AND stage_id=:id",
                                dict(key=key, id=stage["stage_id"], error=encoded(detail)))
            self._update(key, "cancelled" if snapshot["status"] == "cancelled" else "partial", "synthesis",
                         {"errors": [detail], "coverage": self._coverage(request, manifest, False)})
            return
        stage.update(output_json=encoded(output), source_run_ids_json=encoded([stage["run_id"]]))
        with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
            self.db.execute("""UPDATE knowledge_synthesis_stages SET output_json=:output,source_run_ids_json=:runs
                WHERE task_key=:key AND stage_id=:id""", dict(key=key, id=stage["stage_id"],
                    output=stage["output_json"], runs=stage["source_run_ids_json"]))
        self._publish_stage(row, request, stage, check)

    def _prepare_stage(self, row, request, manifest, stage, inputs, cache, check):
        key = row["key"]
        run_id = "knowledge-synthesis:" + identity([key, stage["stage_id"]])
        spec = {name: deepcopy(value) for name, value in request["spec"].items() if name != "messages"}
        from .execution import configure, prepare_workspace
        configure(self.knowledge, spec)
        spec.update(run_id=run_id, domain={**spec["domain"], "kind": "research_task", "id": run_id},
            messages=[{"message_id": run_id + ":role", "role": "system", "content": [{"type": "text",
                "text": language.prompt(stage["kind"], manifest["planning"]["output_target_chars"])}]},
                {"message_id": run_id + ":inputs", "role": "user", "content": [{"type": "text",
                    "text": encoded(language.body(request, inputs, stage["kind"]))}, *language.native_context(request)]}])
        sequence = self.db.execute("SELECT rowid FROM knowledge_syntheses WHERE key=:key", {"key": key}).fetchone()[0]
        prepare_workspace(spec, f"synthesis-{sequence:06d}/{stage['kind']}-{stage['level']}-{stage['position']}")
        check()
        with self.db.transaction(write=True, owner=("knowledge-synthesis", key)):
            RunBindings.reserve(self.db, self._owner(key, stage), stage["stage_id"], spec)
            self.db.execute("""UPDATE knowledge_synthesis_stages SET run_id=:run,cache_key=:cache
                WHERE task_key=:key AND stage_id=:id""",
                dict(key=key, id=stage["stage_id"], run=run_id, cache=cache))
        return spec

    def _publish_stage(self, row, request, stage, check):
        inputs, output = json.loads(stage["inputs_json"]), json.loads(stage["output_json"])
        refs = {encoded(item[name]): item[name] for item in inputs
                for name in ("material_ref", "representation_ref", "overview_ref", "source_ref") if item.get(name)}
        record = {"schema": "aros.knowledge-synthesis-part", "schema_version": request.get("version", 1),
                  "question": request["question"], "stage_id": stage["stage_id"], "inputs": inputs, **output,
                  "source_run_ids": json.loads(stage["source_run_ids_json"])}
        check()
        published, record = publish_record(self.knowledge, row["key"], dict(command_id="knowledge-synthesis-part:" + identity([row["key"], stage["stage_id"]]),
            scope=json.loads(row["scope_json"]), kind="knowledge_synthesis_part", title=request["question"],
            text=encoded(record), media_type="application/json", sources=[{"ref": ref} for ref in refs.values()],
            relations=[{"predicate": "derived_from", "target": ref} for ref in refs.values()]), check,
            stage_id=stage["stage_id"])
        output = {name: record[name] for name in ("summary", "covered_inputs", *language.FINDINGS)}
        check()
        with self.db.transaction(write=True, owner=("knowledge-synthesis", row["key"])):
            self.db.execute("""UPDATE knowledge_synthesis_stages SET output_ref_json=:ref,output_json=:output,
                inputs_json=:inputs,source_run_ids_json=:runs WHERE task_key=:key AND stage_id=:id""",
                dict(key=row["key"], id=stage["stage_id"], ref=encoded(published["ref"]), output=encoded(output),
                     inputs=encoded(record["inputs"]), runs=encoded(record["source_run_ids"])))
        self._update(row["key"], "pending", "synthesis")

    @staticmethod
    def _coverage(request, manifest, synthesized):
        materials = manifest["materials"]
        direct = request.get("version", 1) >= 2
        interpreted = sum(bool((item.get("coverage") or {}).get("reading_complete"))
                          if direct else bool(item["overview_ref"]) for item in materials)
        return {"status": "complete" if synthesized and interpreted == len(materials)
                and all(item["status"] == "ready" for item in materials) else "partial",
                "basis": ("selected_parsed_sources_not_independent_verification" if direct
                          else "selected_material_interpretations_not_independent_source_verification"),
                "synthesis_complete": synthesized, "selected_materials": len(materials), "interpreted_materials": interpreted,
                "materials": [{key: item[key] for key in ("id", "material_ref", "representation_ref", "overview_ref", "status", "coverage")}
                              for item in materials]}

    def _publish(self, row, request, manifest, stages, check):
        final_stage = self.db.execute("""SELECT output_json,inputs_json FROM knowledge_synthesis_stages
            WHERE task_key=:key AND stage_id=:id""", {"key": row["key"], "id": stages[-1]["stage_id"]}).fetchone()
        final, inputs = json.loads(final_stage[0]), json.loads(final_stage[1])
        coverage = self._coverage(request, manifest, True)
        parts = [{"stage_id": stage["stage_id"], "ref": json.loads(stage["output_ref_json"])} for stage in stages]
        runs = list(dict.fromkeys(run for stage in stages for run in json.loads(stage["source_run_ids_json"])))
        record = {"schema": "aros.knowledge-synthesis", "schema_version": request.get("version", 1),
                  "question": request["question"], **final, **manifest, "coverage": coverage,
                  "inputs": inputs, "parts": parts, "final_part_ref": parts[-1]["ref"], "source_run_ids": runs}
        refs = [part["ref"] for part in parts]
        refs += [item[name] for item in manifest["materials"] for name in ("material_ref", "representation_ref", "overview_ref") if item.get(name)]
        if request["previous_ref"]:
            refs.append(request["previous_ref"])
        refs = list({encoded(ref): ref for ref in refs}.values())
        check()
        published, record = publish_record(self.knowledge, row["key"], dict(command_id="knowledge-synthesis:" + row["key"],
            scope=json.loads(row["scope_json"]), kind="knowledge_synthesis", title=request["question"],
            text=encoded(record), media_type="application/json",
            metadata={"summary": final["summary"], "coverage": coverage, "previous_ref": request["previous_ref"]},
            sources=[{"ref": ref} for ref in refs], relations=[{"predicate": "derived_from", "target": ref} for ref in refs]), check)
        coverage, parts, runs = record["coverage"], record["parts"], record["source_run_ids"]
        manifest = {name: record[name] for name in
                    ("materials", "previous_ref", "previous_scope", "selection_changes", "planning") if name in record}
        check()
        from .synthesis_view import retain
        result = {"synthesis_ref": published["ref"], "summary": record["summary"], "coverage": coverage,
             "previous_ref": record.get("previous_ref"), "previous_scope": manifest.get("previous_scope"), "source_run_ids": runs,
             "materials": manifest["materials"], "reused": False}
        status, result, manifest = self._published_result(
            {"status": "ready" if coverage["status"] == "complete" else "partial", "phase": "published"},
            request, result, manifest)
        result = retain(self.knowledge, request, json.loads(row["scope_json"]), result, publication=published, record=record)
        check()
        self._update(row["key"], status, "published",
                     result, manifest={**manifest, "part_refs": [part["ref"] for part in parts]})
