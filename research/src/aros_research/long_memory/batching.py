"""Capacity-bounded extraction/fusion, advanced by the existing worker's sync.

Rows describe immutable inputs, not a second raw archive or a model executor.
Each module admits at most one Run at a time through the shared RunBindings.
"""
from __future__ import annotations

import json
from contextlib import nullcontext

from aros_research.context.capacity import input_limit
from aros_research.context.measurement import needs_initial_refresh
from aros_research.ttcs._runs import NotReady, RunBindings, digest, encode, project_run, transaction
from aros_research.storage.sql import json_int, json_text
from aros_research.ttcs.run_projection import pending_projection as pending_run
from .prompts import MODULES, system_prompt
from .agent import TASK_GUIDANCE, completed_text, has_work, source_read, successor, work_directory
from .model_view import READING_VIEW, READING_VIEWS, material, record, source, sources


def model_for(config, kind, module):
    return config["models"].get(f"{kind}.{module}", config["models"].get(kind, config["model"]))


def capacity(config, kind, module):
    """Plan within selected working targets and known model capacity."""
    routes, limits = [], []
    output = config["output_limits"][kind]
    for model in [model_for(config, kind, module), *config["fallback_models"]]:
        window, completion = model.get("context_window"), model.get("max_output_tokens")
        if completion is not None:
            output = min(output, completion)
        reserve = None
        available, _ = input_limit(model, config.get("context_policy"))
        if window is not None:
            reserve = max(completion or min(output, window // 4), window // 8)
            available = min(available, window - reserve - max(128, window // 20))
        if available is not None:
            if available <= 0:
                raise ValueError("Model output reserve leaves no memory input capacity")
            limits.append(available)
        routes.append({"model": model["model"], "context_window": window,
                       "max_output_tokens": completion, "output_reserve": reserve})
    return {"input_tokens": min(limits) if limits else None, "output_limit": output,
            "routes": routes}


class BatchedMemory:
    def _tokens(self, text):
        # The existing optional summary counter is an estimate, not provider
        # billing. Without it use a conservative UTF-8 byte estimate, not /4.
        return self.count(text) if self.count else len(text.encode("utf-8"))

    def _char_limit(self, request, module, input_limit=None):
        limit = input_limit or request["capacities"][module]["input_tokens"]
        # This bounds materialization, not an invented model context capacity.
        return max(65536, limit * 8) if limit else 1048576

    def _fits(self, request, module, body, output_limit, stage="direct", input_limit=None):
        limit = input_limit if input_limit is not None else request["capacities"][module]["input_tokens"]
        text = encode(body)
        tool_size = self._tokens(encode(request["config"].get("tools", [])))
        guidance_size = self._tokens(TASK_GUIDANCE) if request["config"].get("tools") else 0
        return (len(text) <= self._char_limit(request, module, limit)
                and (limit is None or self._tokens(system_prompt(request["plan"]["kind"], module, output_limit, stage,
                                                               tools=request["config"].get("tools")))
                     + self._tokens(text) + tool_size + guidance_size <= limit))

    def _source_meta(self, request, version_id, cache, *, db=None):
        key = ("meta", version_id)
        if key not in cache:
            with nullcontext(db) if db is not None else transaction(self.path) as reader:
                row = reader.execute("""SELECT length(record) AS length,ref,coverage FROM long_memory_raw
                    WHERE session_id=:session AND version_id=:version""",
                    {"session": request["plan"]["session_id"], "version": version_id}).fetchone()
            if row is None:
                raise KeyError(version_id)
            cache[key] = {"length": row["length"], "source": json.loads(row["ref"])["source"],
                          "ref": json.loads(row["ref"]),
                          "ordinal": json.loads(row["coverage"])["ordinal"]}
        return cache[key]

    def _material_length(self, request, item, cache, *, db=None):
        if "end" in item:
            return item["end"] - item["start"]
        if "raw" in item:
            if item.get("representation") not in READING_VIEWS:
                return self._source_meta(request, item["raw"], cache, db=db)["length"]
        return len(self._material(request, item, cache, **({"db": db} if db is not None else {}))[1])

    def _material(self, request, item, cache, *, db=None):
        if "authored" in item:
            from .revisions import read
            key = ("authored", item["authored"], item["module"])
            if key not in cache:
                saved = read(self, request["plan"]["session_id"], item["authored"])
                cache[key] = {"ref": saved["ref"], "source": saved["request"]["source"],
                              "text": saved["modules"][item["module"]]}
            value = cache[key]
            if "start" in item:
                return {**value, "character_range": [item["start"], item["end"]],
                        "text": value["text"][item["start"]:item["end"]]}, value["text"]
            return value, value["text"]
        if "raw" in item:
            meta = self._source_meta(request, item["raw"], cache, db=db)
            if item.get("representation") in READING_VIEWS:
                representation = item["representation"]
                key = ("reading", representation, item["raw"])
                if key not in cache:
                    with nullcontext(db) if db is not None else transaction(self.path) as reader:
                        saved = reader.execute("SELECT record FROM long_memory_raw WHERE session_id=:session AND version_id=:version",
                            {"session": request["plan"]["session_id"], "version": item["raw"]}).fetchone()
                    view = record(json.loads(saved["record"]), representation=representation)
                    cache[key] = (view, encode(view))
                view, text = cache[key]
                value = {"source": meta["source"], "ref": meta["ref"], "ordinal": meta["ordinal"],
                         "representation": representation}
                if "start" in item:
                    return {**value, "character_range": [item["start"], item["end"]],
                            "reading_fragment": text[item["start"]:item["end"]]}, text
                return {**value, "record": view}, text
            if "start" in item:
                with nullcontext(db) if db is not None else transaction(self.path) as reader:
                    text = reader.execute("SELECT substr(record,:start,:length) FROM long_memory_raw WHERE session_id=:session AND version_id=:version",
                        {"start": item["start"] + 1, "length": item["end"] - item["start"],
                         "session": request["plan"]["session_id"], "version": item["raw"]}).fetchone()[0]
                return {"source": meta["source"], "ref": meta["ref"], "ordinal": meta["ordinal"],
                        "character_range": [item["start"], item["end"]], "original_fragment": text}, text
            key = ("raw", item["raw"])
            if key not in cache:
                with nullcontext(db) if db is not None else transaction(self.path) as reader:
                    row = reader.execute("SELECT record FROM long_memory_raw WHERE session_id=:session AND version_id=:version",
                                     {"session": request["plan"]["session_id"], "version": item["raw"]}).fetchone()
                cache[key] = ({"record": json.loads(row["record"]), "source": meta["source"], "ref": meta["ref"]}, row["record"])
            return cache[key]
        if "anchor" in item:
            key = ("anchor", item["anchor"], item["module"])
            if key not in cache:
                anchor = self._job(item["anchor"])
                cache[key] = {"ref": anchor["publication_ref"], "text": anchor["outputs"][item["module"]]["text"]}
            value = cache[key]
            if "start" in item:
                return {"ref": value["ref"], "character_range": [item["start"], item["end"]],
                        "text": value["text"][item["start"]:item["end"]]}, value["text"]
            return value, value["text"]
        key = ("batch", item["batch"])
        if key not in cache:
            with nullcontext(db) if db is not None else transaction(self.path) as reader:
                row = reader.execute("SELECT output FROM long_memory_batches WHERE job_id=:job AND batch_id=:batch",
                                 {"job": request["plan"]["job_id"], "batch": item["batch"]}).fetchone()
            output = json.loads(row["output"])
            value = {"text": output["text"]}
            # Link only the direct dependency. Older results can recover the
            # same reference from their saved receipt without changing it.
            reading = (output["source_read"] if "source_read" in output else
                       source_read(self.run_snapshot(request["plan"]["job_id"], output["run_id"], db=db)))
            if reading is not None:
                value["source_read"] = reading
            cache[key] = value
        value = cache[key]
        text = value["text"]
        if "start" in item:
            return {**value, "text": text[item["start"]:item["end"]],
                    "character_range": [item["start"], item["end"]]}, text
        return value, text

    def _batch_body(self, request, module, inputs, cache, *, db=None):
        from aros_research.workspace_layout import model_location
        from aros_research.source_tools import arguments as read_arguments
        plan = request["plan"]
        directory = work_directory(request["config"], module)
        body = {"session_id": plan["session_id"], "goal": request["goal"], "kind": plan["kind"],
                "module": module, "raw_sources": [], "research_root": model_location(".", directory)}
        if request["config"].get("memory_directory"):
            body["memory_directory"] = model_location(request["config"]["memory_directory"], directory)
            if request["config"].get("tools"):
                body["working_directory"] = "."
        if request["config"].get("source_working_directory"):
            body["source_working_directory"] = model_location(request["config"]["source_working_directory"], directory)
        if plan["kind"] == "review":
            body["question"] = plan["question"]
        for item in inputs:
            value, _ = self._material(request, item, cache, db=db)
            if value.get("source_read"):
                value = {**value, "source_read": read_arguments(value["source_read"], request["config"].get("tools"))}
            field = ("raw_sources" if "raw" in item else "dense_anchors" if "anchor" in item
                     else "authored_memory" if "authored" in item else "extractions")
            body.setdefault(field, []).append(material(value))
        return body

    def _pack(self, request, module, inputs, output_limit, stage, cache, input_limit=None, *, db=None):
        char_limit = self._char_limit(request, module, input_limit)
        owner = {"db": db} if db is not None else {}
        def fits(items):
            if sum(self._material_length(request, item, cache, **owner) for item in items) > char_limit:
                return False
            return self._fits(request, module, self._batch_body(request, module, items, cache, **owner),
                              output_limit, stage, input_limit)
        if not fits([]):
            raise ValueError("Model capacity cannot hold the Navigator instructions and research goal")
        groups, group = [], []
        for item in inputs:
            if fits([*group, item]):
                group.append(item)
                continue
            if group:
                groups.append(group)
                group = []
                cache.clear()
            if fits([item]):
                group = [item]
                continue
            # Split the declared reading representation. Legacy raw ranges still
            # address canonical stored JSON; no existing offsets are reinterpreted.
            start = item.get("start", 0)
            end = item.get("end", start + self._material_length(request, item, cache, **owner))
            while start < end:
                low, high = start, min(end, start + char_limit)
                while low < high:
                    middle = (low + high + 1) // 2
                    if fits([{**item, "start": start, "end": middle}]):
                        low = middle
                    else:
                        high = middle - 1
                if low == start:
                    raise ValueError("Model capacity cannot hold a source identity and original fragment")
                groups.append([{**item, "start": start, "end": low}])
                start = low
                cache.clear()
        if group:
            groups.append(group)
        return groups

    def _intermediate_limit(self, request, module, input_limit=None):
        limits = request["capacities"][module]
        available = input_limit if input_limit is not None else limits["input_tokens"]
        if available is None:
            return limits["output_limit"]
        overhead = self._tokens(system_prompt(request["plan"]["kind"], module, limits["output_limit"], "merge",
                                             tools=request["config"].get("tools")))
        overhead += self._tokens(encode(self._batch_body(request, module, [], {})))
        ceiling = min(limits["output_limit"], (available - overhead - 256) // 4)
        if ceiling <= 0:
            raise ValueError("Model capacity leaves no room for extraction and fusion")
        return ceiling

    def _batch_layout(self, request):
        modules = ("review",) if request["plan"]["kind"] == "review" else MODULES
        request["capacities"] = {module: capacity(request["config"], request["plan"]["kind"], module) for module in modules}
        for limits in request["capacities"].values():
            limits["input_measure"] = "estimated" if self.count else "utf8_byte_estimate"
        rows = []
        for module in modules:
            limits = request["capacities"][module]
            inputs = [{"raw": ref["version_id"], "representation": READING_VIEW} for ref in request["plan"]["raw_refs"]]
            if request["plan"]["anchor_job"]:
                inputs.insert(0, {"anchor": request["plan"]["anchor_job"], "module": module})
            if request["plan"].get("authored_revision"):
                from .revisions import read
                authored = read(self, request["plan"]["session_id"], request["plan"]["authored_revision"])
                if module in authored["modules"]:
                    inputs.insert(0, {"authored": authored["revision"], "module": module})
            ceiling = self._intermediate_limit(request, module)
            limits["intermediate_limit"] = ceiling
            groups = self._pack(request, module, inputs, ceiling, "extract", {}) or [[]]
            stage = "extract"
            if len(groups) == 1 and all("start" not in item for item in groups[0]):
                stage, ceiling = "direct", limits["output_limit"]
            else:
                request["batching"] = "raw-extraction-fusion.v1"
            for position, group in enumerate(groups):
                rows.append(self._batch_row(module, 0, position, stage, group, ceiling))
        return rows

    @staticmethod
    def _batch_row(module, level, position, stage, inputs, ceiling, parent_id="", input_limit=None):
        ident = f"{parent_id}/part:{level}:{position}" if parent_id else f"{module}:batch:{level}:{position}"
        return {"batch_id": ident, "module": module, "level": level, "parent_id": parent_id,
                "position": position, "stage": stage, "inputs": inputs, "output_limit": ceiling,
                "input_limit": input_limit}

    @staticmethod
    def _save_batches(db, job_id, batches):
        for row in batches:
            from .refresh import retired
            previous = db.execute("SELECT recovery FROM long_memory_batches WHERE job_id=:job AND batch_id=:batch",
                                  {"job": job_id, "batch": row["batch_id"]}).fetchone()
            if previous and retired(previous):
                db.execute("""UPDATE long_memory_batches SET inputs=:inputs,output_limit=:output_limit,
                    stage=:stage,input_limit=:input_limit,split=0,recovery=NULL,error=NULL,output=NULL
                    WHERE job_id=:job AND batch_id=:batch_id""",
                    {**row, "job": job_id, "inputs": encode(row["inputs"])})
                continue
            db.execute("""INSERT INTO long_memory_batches
                (job_id,batch_id,module,level,position,stage,inputs,output_limit,parent_id,input_limit)
                VALUES(:job,:batch_id,:module,:level,:position,:stage,:inputs,:output_limit,:parent_id,:input_limit)
                ON CONFLICT(job_id,batch_id) DO NOTHING""",
                {**row, "job": job_id, "inputs": encode(row["inputs"])})

    def _batch_rows(self, job_id, *, metadata_only=False, db=None):
        if db is None:
            with transaction(self.path) as db:
                return self._batch_rows(job_id, metadata_only=metadata_only, db=db)
        fields = "*" if not metadata_only else """job_id,batch_id,module,level,position,stage,inputs,
            output_limit,branch_id,error,parent_id,split,input_limit,recovery,
            CASE WHEN output IS NULL THEN NULL ELSE '{}' END AS output"""
        fields += "," + json_text(db.dialect, "output", "run_id") + " AS output_run_id"
        rows = db.execute(f"SELECT {fields} FROM long_memory_batches WHERE job_id=:job ORDER BY module,level,position", {"job": job_id}).fetchall()
        return [{**dict(row), "inputs": json.loads(row["inputs"]),
                 "output": json.loads(row["output"]) if row["output"] else None} for row in rows]

    def _invalidate_batches(self, db, job_id, batch_ids):
        rows = self._batch_rows(job_id, metadata_only=True, db=db)
        affected = set(batch_ids)
        while True:
            before = len(affected)
            affected.update(row["parent_id"] for row in rows if row["batch_id"] in affected and row["parent_id"])
            affected.update(row["batch_id"] for row in rows
                            if any(item.get("batch") in affected for item in row["inputs"]))
            if len(affected) == before:
                break
        modules = {row["module"] for row in rows if row["batch_id"] in affected}
        if not modules:
            return False
        job = db.execute("SELECT status,outputs,publication_request FROM long_memory_jobs WHERE job_id=:job",
                         {"job": job_id}).fetchone()
        if job["publication_request"] or job["status"] == "conflict":
            return False
        for batch_id in affected:
            db.execute("UPDATE long_memory_batches SET output=NULL WHERE job_id=:job AND batch_id=:batch",
                       {"job": job_id, "batch": batch_id})
        outputs = {key: value for key, value in json.loads(job["outputs"]).items() if key not in modules}
        db.execute("UPDATE long_memory_jobs SET outputs=:outputs,status=:status WHERE job_id=:job",
                   {"outputs": encode(outputs), "status": "running" if job["status"] == "ready" else job["status"], "job": job_id})
        return True

    def _invalidate_input_outputs(self, db, job_id, outputs):
        from .inputs import pending
        if not outputs or not db.execute("SELECT 1 FROM long_memory_inputs WHERE job_id=:job LIMIT 1", {"job": job_id}).fetchone():
            return False
        stale = set()
        for output in outputs.values():
            row = db.execute("SELECT snapshot FROM auxiliary_runs WHERE run_id=:run", {"run": output["run_id"]}).fetchone()
            if row and row["snapshot"] and pending(self, job_id, json.loads(row["snapshot"]), db=db):
                stale.add(output["run_id"])
        batches = self._batch_rows(job_id, metadata_only=True, db=db) if stale else []
        return self._invalidate_batches(db, job_id, [row["batch_id"] for row in batches
            if not row["split"] and row["output_run_id"] in stale]) if stale else False

    def _updated_sources(self, job, batch, snapshot, *, db=None):
        if db is None:
            with self._write_job(job["job_id"]) as db:
                return self._updated_sources(job, batch, snapshot, db=db)
        rows = {row["batch_id"]: row for row in self._batch_rows(job["job_id"], metadata_only=True, db=db)}
        batch = rows[batch["batch_id"]]
        from .refresh import replan, retired
        if retired(batch):
            return None
        dependencies = {item["batch"] for item in batch["inputs"] if "batch" in item}
        if not dependencies:
            return []
        if any(rows[key]["output"] is None for key in dependencies):
            return None
        previous = next(message for message in reversed(snapshot["spec"]["messages"])
                        if message["message_id"].endswith(":sources"))
        body = sources(self._input_body(job["request"], batch, db=db))
        if sources(json.loads(previous["content"][0]["text"])) == body:
            return []
        if (any("start" in item and item.get("source_run_id") != rows[item["batch"]]["output_run_id"]
                for item in batch["inputs"] if "batch" in item)
                or not self._fits(job["request"], batch["module"], self._input_body(job["request"], batch, db=db),
                                  batch["output_limit"], batch["stage"], batch["input_limit"])):
            if not replan(self, job, batch, db):
                return None
            batch = next(row for row in self._batch_rows(job["job_id"], metadata_only=True, db=db)
                         if row["batch_id"] == batch["batch_id"])
            if retired(batch):
                return None
            body = sources(self._input_body(job["request"], batch, db=db))
        from aros_research.context.compiler import text_message
        return [text_message("memory-refresh:" + digest([job["job_id"], batch["batch_id"], body]) + ":sources", "user", encode(body))]

    def _input_body(self, request, batch, *, db=None):
        body = self._batch_body(request, batch["module"], batch["inputs"], {}, db=db)
        if batch["stage"] != "direct":
            return body
        candidate = {**body, "covered_steps": [
            {"source": source(row["source"]), "ordinal": row["ordinal"]} for row in request["plan"]["coverage"]]}
        anchors = candidate.pop("dense_anchors", [])
        if anchors:
            anchor = self._job(request["plan"]["anchor_job"])
            candidate["dense_anchor"] = {**anchors[0], "covered_steps": [
                {"source": source(row["source"]), "ordinal": row["ordinal"]} for row in anchor["request"]["plan"]["coverage"]]}
        return candidate if self._fits(request, batch["module"], candidate, batch["output_limit"],
                                       "direct", batch["input_limit"]) else body

    def _ensure_batches(self, job):
        """Adopt saved pre-batching Runs without changing their frozen inputs."""
        with transaction(self.path) as db:
            if db.execute("SELECT 1 FROM long_memory_batches WHERE job_id=:job LIMIT 1", {"job": job["job_id"]}).fetchone():
                return
        request, modules = job["request"], ("review",) if job["kind"] == "review" else MODULES
        request.setdefault("capacities", {module: capacity(request["config"], job["kind"], module) for module in modules})
        latest = {row["branch_id"].split(":", 1)[0]: row for row in self.runs.rows("long-memory:" + job["job_id"])}
        with self._write_job(job["job_id"]) as db:
            for module in modules:
                inputs = [{"raw": ref["version_id"]} for ref in request["plan"]["raw_refs"]]
                if request["plan"]["anchor_job"]:
                    inputs.insert(0, {"anchor": request["plan"]["anchor_job"], "module": module})
                batch = self._batch_row(module, 0, 0, "direct", inputs, request["capacities"][module]["output_limit"])
                self._save_batches(db, job["job_id"], [batch])
                output = job["outputs"].get(module)
                db.execute("""UPDATE long_memory_batches SET branch_id=:branch,output=:output
                    WHERE job_id=:job AND batch_id=:batch AND branch_id IS NULL""",
                    {"branch": latest[module]["branch_id"], "output": encode(output) if output else None,
                     "job": job["job_id"], "batch": batch["batch_id"]})
            db.execute("UPDATE long_memory_jobs SET request=:request WHERE job_id=:job", {"request": encode(request), "job": job["job_id"]})

    def _dispatch_batches(self, job_id):
        job = self._job(job_id)
        if job["status"] != "running":
            return
        rows, selected = self._batch_rows(job_id, metadata_only=True), {}
        busy = {row["branch_id"].split(":", 1)[0] for row in self.pending_runs.rows("long-memory:" + job_id)}
        for row in rows:
            if not row["split"] and row["output"] is None and row["module"] not in busy:
                selected.setdefault(row["module"], row)
        for row in selected.values():
            if row["branch_id"] or row["error"]:
                continue
            dependencies = [item for item in row["inputs"] if "batch" in item]
            if dependencies:
                from .refresh import replan, retired
                with self._write_job(job_id) as db:
                    current = {item["batch_id"]: item for item in self._batch_rows(job_id, metadata_only=True, db=db)}
                    if any(current[item["batch"]]["output"] is None for item in dependencies):
                        continue
                    if any(item.get("source_run_id") != current[item["batch"]]["output_run_id"] for item in dependencies):
                        if not replan(self, job, row, db):
                            continue
                        row = next(item for item in self._batch_rows(job_id, metadata_only=True, db=db)
                                   if item["batch_id"] == row["batch_id"])
                        if retired(row):
                            continue
            body = self._input_body(job["request"], row)
            spec = self._run_spec(job["request"], row["module"], body, row["output_limit"], row["stage"])
            with transaction(self.path) as db:
                run_id = json_text(db.dialect, "recovery", "run_id")
                input_limit = json_int(db.dialect, "recovery", "next_input_limit")
                learned = db.execute(f"""SELECT recovery FROM long_memory_batches WHERE job_id=:job AND module=:module
                    AND error IS NULL AND {run_id} IS NOT NULL
                    ORDER BY {input_limit} LIMIT 1""", {"job": job_id, "module": row["module"]}).fetchone()
            if learned:
                learned = json.loads(learned["recovery"])
                if not self._fits(job["request"], row["module"], body, row["output_limit"], row["stage"], learned["next_input_limit"]):
                    self._repartition(job, row, None, spec, learned=learned)
                    continue
            with self._write_job(job_id) as db:
                live = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
                if live["status"] != "running":
                    break
                busy = db.execute(f"""SELECT 1 FROM auxiliary_runs WHERE owner=:owner
                    AND (branch_id=:module OR branch_id LIKE :pattern) AND ({pending_run(db.dialect)}) LIMIT 1""",
                    {"owner": "long-memory:" + job_id, "module": row["module"], "pattern": row["module"] + ":%"}).fetchone()
                if busy:
                    continue
                changed = db.execute("UPDATE long_memory_batches SET branch_id=:batch WHERE job_id=:job AND batch_id=:batch AND branch_id IS NULL",
                                     {"batch": row["batch_id"], "job": job_id}).rowcount
                if changed:
                    from .inputs import append
                    append(self, spec, job_id, db=db)
                    RunBindings.reserve(db, "long-memory:" + job_id, row["batch_id"], spec)
        self.runs.flush("long-memory:" + job_id)

    def _repartition(self, job, batch, run, spec, *, learned=None):
        """A real capacity refusal shrinks only this node, never its siblings."""
        request, module = job["request"], batch["module"]
        measured = sum(self._tokens(block["text"]) for message in spec["messages"]
                       for block in message["content"] if block.get("type") == "text")
        stage = "merge" if any("batch" in item for item in batch["inputs"]) else "extract"
        fixed = self._tokens(system_prompt(job["kind"], module, batch["output_limit"], stage,
                                          tools=request["config"].get("tools")))
        fixed += self._tokens(encode(self._batch_body(request, module, [], {})))
        if learned:
            limit = learned["next_input_limit"]
            recovery = {"source_run_id": learned["run_id"], "reason": "observed_context_capacity",
                        "next_input_limit": limit}
        else:
            limit = min(measured - 1, fixed + max(0, measured - fixed) // 2)
            if batch["input_limit"] is not None:
                limit = min(limit, batch["input_limit"] - 1)
            recovery = {"run_id": run["run_id"], "reason": run["waiting_reason"],
                        "rejected_input_estimate": measured, "next_input_limit": limit}
        error, children = None, []
        try:
            ceiling = min(batch["output_limit"], self._intermediate_limit(request, module, limit))
            groups = self._pack(request, module, batch["inputs"], ceiling, stage, {}, limit)
            if not groups:
                raise ValueError("No reducible source content remains beside the required instructions")
            children = [self._batch_row(module, 0, pos, stage, inputs, ceiling, batch["batch_id"], limit)
                        for pos, inputs in enumerate(groups)]
        except ValueError as exc:
            error = {"status": "failed", "code": "memory_capacity", "message": str(exc),
                     "run_id": run["run_id"] if run else learned["run_id"]}
        owner = "long-memory:" + job["job_id"]
        with self._write_job(job["job_id"]) as db:
            live = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:job", {"job": job["job_id"]}).fetchone()
            if live["status"] != "running":
                return
            changed = db.execute("""UPDATE long_memory_batches SET split=:split,recovery=:recovery,error=:error
                WHERE job_id=:job AND batch_id=:batch
                AND (branch_id=:branch OR (branch_id IS NULL AND CAST(:branch AS TEXT) IS NULL))
                AND output IS NULL AND split=0 AND error IS NULL""",
                {"split": int(error is None), "recovery": encode(recovery), "error": encode(error) if error else None,
                 "job": job["job_id"], "batch": batch["batch_id"], "branch": batch["branch_id"]}).rowcount
            if changed:
                self._save_batches(db, job["job_id"], children)
                if run:
                    RunBindings.enqueue(db, owner, batch["branch_id"], "cancel", {}, "memory-capacity:" + run["run_id"])

    def _batch_output(self, job, run):
        snapshot = self.run_snapshot(job["job_id"], run["run_id"])
        text = completed_text(snapshot)
        output = self._validate_output(job, {**run, "content": [{"type": "text", "text": text}]})
        return {**{key: output[key] for key in ("text", "run_id", "token_count")},
                "source_read": source_read(snapshot)}

    def _continue_children(self, job, batch, snapshot, messages, initial_job_deliveries=()):
        from .children import append_messages, CHILD_FEEDBACK
        previous_run = snapshot["spec"]["run_id"]
        receipt = digest([previous_run, messages, list(initial_job_deliveries)])
        run_id = "memory-children-" + receipt
        usage = (self.runs.gateway.usage(previous_run)
                 if snapshot["spec"].get("budget", {}).get("max_total_tokens") is not None else None)
        spec = append_messages(successor(snapshot, run_id, CHILD_FEEDBACK, usage=usage), messages)
        branch = batch["batch_id"] + ":children:" + receipt
        with self._write_job(job["job_id"]) as db:
            current = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:job", {"job": job["job_id"]}).fetchone()
            if current["status"] != "running":
                return
            updated = self._updated_sources(job, batch, snapshot, db=db)
            if updated is None:
                return
            for message in updated:
                message["message_id"] = run_id + ":sources"
            append_messages(spec, updated)
            changed = db.execute("""UPDATE long_memory_batches SET branch_id=:next
                WHERE job_id=:job AND batch_id=:batch AND branch_id=:previous AND output IS NULL AND error IS NULL""",
                {"next": branch, "job": job["job_id"], "batch": batch["batch_id"], "previous": batch["branch_id"]}).rowcount
            if changed:
                from .inputs import append
                append(self, spec, job["job_id"], db=db)
                delivery = {"initial_job_deliveries": list(initial_job_deliveries)} if initial_job_deliveries else {}
                RunBindings.reserve(db, "long-memory:" + job["job_id"], branch, spec, **delivery,
                    initial_context_refresh=has_work(snapshot) and needs_initial_refresh(spec))

    def _sync_batches(self, job_id):
        owner = "long-memory:" + job_id
        job = self._job(job_id)
        # RunBindings owns durable observations. Only uncollected batch results
        # change this domain; repeated worker polls do not reread original Steps.
        observed = {row["branch_id"] for row in self.pending_runs.rows(owner)}
        self.pending_runs.refresh(owner)
        child_waits = []
        for batch in self._batch_rows(job_id, metadata_only=True):
            if batch["split"] or batch["output"] is not None or batch["error"] or not batch["branch_id"]:
                continue
            with transaction(self.path) as db:
                row = dict(db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner AND branch_id=:branch",
                                      {"owner": owner, "branch": batch["branch_id"]}).fetchone())
            run = project_run(row)
            observed.add(batch["branch_id"])
            snapshot = json.loads(row["snapshot"]) if row["snapshot"] else None
            children = self._child_state(job, snapshot) if snapshot is not None else {"pending": [], "messages": []}
            output, error = None, None
            if run["status"] == "completed":
                if children["pending"]:
                    child_waits.append({"batch_id": batch["batch_id"], **children})
                    continue
                if children["messages"] or children.get("initial_job_deliveries"):
                    self._continue_children(job, batch, snapshot, children["messages"], children.get("initial_job_deliveries", ()))
                    continue
                try:
                    output = self._batch_output(job, run)
                except ValueError as exc:
                    error = {"status": "invalid_output", "message": str(exc), "run_id": run["run_id"]}
            elif run["status"] in {"failed", "cancelled"}:
                error = {"status": run["status"], "error": run["error"], "run_id": run["run_id"],
                         **{name: run[name] for name in ("planned_run_id", "native_created") if name in run}}
            elif run["status"] == "waiting" and run["waiting_reason"] in {"context_limit", "context_refresh"}:
                if not has_work(json.loads(row["snapshot"])):
                    self._repartition(job, batch, run, json.loads(row["spec"]))
            if output is not None or error is not None:
                continue_inputs = False
                with self._write_job(job_id) as db:
                    current = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
                    if current["status"] != "running":
                        continue
                    if output is not None:
                        from .inputs import pending
                        updated = self._updated_sources(job, batch, snapshot, db=db)
                        if updated is None:
                            continue
                        continue_inputs = bool(updated or pending(self, job_id, snapshot, db=db))
                    if continue_inputs:
                        output = None
                    db.execute("""UPDATE long_memory_batches SET output=:output,error=:error
                        WHERE job_id=:job AND batch_id=:batch AND branch_id=:branch AND output IS NULL""",
                        {"output": encode(output) if output else None, "error": encode(error) if error else None,
                         "job": job_id, "batch": batch["batch_id"], "branch": batch["branch_id"]})
                if continue_inputs:
                    self._continue_children(job, batch, snapshot, [])
        self._advance_batches(job_id)
        self.runs.flush(owner)
        self._dispatch_batches(job_id)
        view = self._poll_view(job_id, observed)
        return {**view, "waiting_reason": "child_work", "child_work": child_waits} if child_waits else view

    def _advance_batches(self, job_id):
        job, rows = self._job(job_id), self._batch_rows(job_id, metadata_only=True)
        from .refresh import retired
        observed = {row["batch_id"]: (row["branch_id"], row["output_run_id"], row["split"], row["error"]) for row in rows}
        rows = [row for row in rows if not retired(row)]
        errors = {row["batch_id"]: json.loads(row["error"]) for row in rows if row["error"]}
        next_rows, outputs, satisfied = [], dict(job["outputs"]), []
        satisfied_ids = set()
        by_id = {row["batch_id"]: row for row in rows}
        families = {(row["module"], row["parent_id"]) for row in rows}
        # A repaired node remains the same dependency for its parent. Resolve
        # deepest families first, preserving every already completed sibling.
        for module, parent_id in sorted(families, key=lambda key: -len(key[1])):
            if not parent_id and module in outputs:
                continue
            family = [row for row in rows if (row["module"], row["parent_id"]) == (module, parent_id)]
            level = max(row["level"] for row in family)
            current = [row for row in family if row["level"] == level]
            if any(row["batch_id"] in satisfied_ids for row in current):
                continue  # Persist repaired dependencies before loading their text for fusion.
            if any(row["output"] is None for row in current):
                continue
            if len(current) == 1:
                output = current[0]["output"]
                if not output:
                    if parent_id and by_id[parent_id]["output"] is not None:
                        continue
                    with transaction(self.path) as db:
                        output = json.loads(db.execute("SELECT output FROM long_memory_batches WHERE job_id=:job AND batch_id=:batch",
                                                       {"job": job_id, "batch": current[0]["batch_id"]}).fetchone()[0])
                if parent_id:
                    parent = by_id[parent_id]
                    if parent["output"] is None:
                        parent["output"] = output
                        satisfied.append((parent_id, parent["output"]))
                        satisfied_ids.add(parent_id)
                else:
                    plan = job["request"]["plan"]
                    outputs[module] = {**output, "coverage_sha256": plan["coverage_sha256"],
                                       "coverage_count": len(plan["coverage"])}
                continue
            inputs = [{"batch": row["batch_id"], "source_run_id": row["output_run_id"]} for row in current]
            limits = job["request"]["capacities"][module]
            input_limit = current[0]["input_limit"]
            ceiling = self._intermediate_limit(job["request"], module, input_limit)
            groups = self._pack(job["request"], module, inputs, ceiling, "merge", {}, input_limit)
            if len(groups) == 1:
                ceiling = by_id[parent_id]["output_limit"] if parent_id else limits["output_limit"]
            next_rows.extend(self._batch_row(module, level + 1, pos, "merge", group, ceiling, parent_id, input_limit)
                             for pos, group in enumerate(groups))
        with self._write_job(job_id) as db:
            live = db.execute("SELECT status,outputs FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
            if live["status"] != "running":
                return
            current = self._batch_rows(job_id, metadata_only=True, db=db)
            if observed != {row["batch_id"]: (row["branch_id"], row["output_run_id"], row["split"], row["error"]) for row in current}:
                return
            outputs.update(json.loads(live["outputs"]))
            if self._invalidate_input_outputs(db, job_id, outputs):
                return
            for parent_id, output in satisfied:
                db.execute("UPDATE long_memory_batches SET output=:output WHERE job_id=:job AND batch_id=:batch AND output IS NULL",
                           {"output": encode(output), "job": job_id, "batch": parent_id})
            self._save_batches(db, job_id, next_rows)
            # An unfinished sibling may still be running when one batch fails.
            # Wait for it to settle before exposing an explicit retry boundary.
            active = db.execute("""SELECT 1 FROM long_memory_batches WHERE job_id=:job AND split=0
                AND branch_id IS NOT NULL AND output IS NULL AND error IS NULL LIMIT 1""", {"job": job_id}).fetchone()
            status = "running"
            if errors and not active:
                status = "failed" if any(error["status"] == "failed" for error in errors.values()) else "invalid_output"
                if all(error["status"] == "cancelled" for error in errors.values()):
                    status = "cancelled"
            elif len(outputs) == (1 if job["kind"] == "review" else len(MODULES)):
                status = "ready"
            db.execute("UPDATE long_memory_jobs SET status=:status,outputs=:outputs,errors=:errors WHERE job_id=:job",
                       {"status": status, "outputs": encode(outputs), "errors": encode(errors), "job": job_id})

    def _retry_batches(self, job_id, command_id):
        owner = "long-memory:" + job_id
        with transaction(self.path) as db:
            repeated = db.execute("SELECT 1 FROM long_memory_retries WHERE job_id=:job AND command_id=:command",
                                  {"job": job_id, "command": command_id}).fetchone()
        if repeated:
            self.runs.flush(owner)
            return self.get(job_id)
        self.pending_runs.refresh(owner)
        job = self._job(job_id)
        rows = self._batch_rows(job_id)
        bindings = {row["branch_id"]: row for row in self.runs.rows(owner)}
        recovered, replacements, deliveries, refreshes = {}, {}, {}, {}
        for row in rows:
            if row["split"] or not row["branch_id"] or row["output"] is not None:
                continue
            binding = bindings[row["branch_id"]]
            run = project_run(binding)
            if run["status"] not in {"completed", "failed", "cancelled"}:
                raise NotReady("Recover outstanding Run controls before replacing batches")
            snapshot = json.loads(binding["snapshot"]) if binding["snapshot"] else None
            if snapshot is None:
                if (run.get("native_created") is not False or run["status"] != "failed"
                        or (run.get("error") or {}).get("code") != "preparation_rejected"):
                    raise NotReady("Recover the original memory Run observation before retrying")
                spec = json.loads(binding["spec"])
                spec["run_id"] = "long-memory-" + digest([job_id, row["batch_id"], command_id])
                replacements[row["batch_id"]] = spec
                with transaction(self.path) as db:
                    creation = db.execute("""SELECT payload FROM auxiliary_commands
                        WHERE owner=:owner AND branch_id=:branch AND operation='create' ORDER BY ordinal LIMIT 1""",
                        {"owner": owner, "branch": row["branch_id"]}).fetchone()
                payload = json.loads(creation["payload"])
                deliveries[row["batch_id"]] = payload.get("initial_job_deliveries", [])
                refreshes[row["batch_id"]] = payload.get("initial_context_refresh", False)
                continue
            children = self._child_state(job, snapshot)
            if children["pending"]:
                raise NotReady("The original Memory batch still owns unfinished child work")
            if run["status"] == "completed" and not children["messages"] and not children.get("initial_job_deliveries"):
                try:
                    recovered[row["batch_id"]] = self._batch_output(job, run)
                except ValueError:
                    pass
            if row["batch_id"] not in recovered:
                usage = (self.runs.gateway.usage(run["run_id"])
                         if snapshot["spec"].get("budget", {}).get("max_total_tokens") is not None else None)
                feedback = row["error"] or "Complete the interrupted memory task."
                if run["status"] == "cancelled" and not has_work(snapshot):
                    feedback = None
                replacements[row["batch_id"]] = successor(snapshot,
                    "long-memory-" + digest([job_id, row["batch_id"], command_id]),
                    feedback, usage=usage)
                from .children import append_messages
                append_messages(replacements[row["batch_id"]], children["messages"])
                deliveries[row["batch_id"]] = children.get("initial_job_deliveries", [])
                from .inputs import append
                append(self, replacements[row["batch_id"]], job_id)
        with self._write_job(job_id) as db:
            if not db.execute("SELECT 1 FROM long_memory_retries WHERE job_id=:job AND command_id=:command",
                              {"job": job_id, "command": command_id}).fetchone():
                live = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
                if live["status"] not in {"failed", "invalid_output", "cancelled"}:
                    raise NotReady("Retry requires settled failed/cancelled/invalid batches")
                for row in rows:
                    if row["split"] or row["output"] is not None or not row["branch_id"]:
                        continue
                    if row["batch_id"] in recovered:
                        db.execute("UPDATE long_memory_batches SET output=:output,error=NULL WHERE job_id=:job AND batch_id=:batch",
                                   {"output": encode(recovered[row["batch_id"]]), "job": job_id, "batch": row["batch_id"]})
                        continue
                    branch = row["batch_id"] + ":retry:" + digest(command_id)
                    from .inputs import append
                    spec = append(self, replacements[row["batch_id"]], job_id, db=db)
                    delivery = {"initial_job_deliveries": deliveries[row["batch_id"]]} if deliveries[row["batch_id"]] else {}
                    RunBindings.reserve(db, owner, branch, spec, **delivery,
                        initial_context_refresh=refreshes.get(row["batch_id"],
                            has_work({"spec": spec}) and needs_initial_refresh(spec)))
                    db.execute("UPDATE long_memory_batches SET branch_id=:branch,error=NULL WHERE job_id=:job AND batch_id=:batch",
                               {"branch": branch, "job": job_id, "batch": row["batch_id"]})
                db.execute("INSERT INTO long_memory_retries(job_id,command_id) VALUES(:job,:command)", {"job": job_id, "command": command_id})
                db.execute("UPDATE long_memory_jobs SET status='running',errors='{}' WHERE job_id=:job", {"job": job_id})
        self.runs.flush(owner)
        return self.sync(job_id)
