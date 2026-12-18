"""Material-version interpretation, advanced by the existing Knowledge worker.

SQL owns requests and completed stages; Universe owns immutable sources and
published interpretations. Every model attempt is a normal Knowledge Run.
"""
from __future__ import annotations

import base64
import codecs
from copy import deepcopy
import json

from ..database import local_path
from ..storage.sql import json_bool, json_int, json_text
from ._storage import encoded, identity, normalize_scope, operation_lock, scope_filter
from .client import UniverseConflict
from .overview_identity import decode as decode_identity, fields as identity_fields
from .overview_prompt import VERSION, input_capacity, prompt, size
from .overview_view import render as _markdown


TERMINAL = {"ready", "partial", "failed", "cancelled", "unavailable"}


def _ref(value):
    if not isinstance(value, dict) or any(not isinstance(value.get(k), str) or not value[k]
                                          for k in ("origin", "object_id", "version_id")):
        raise ValueError("An exact origin/object_id/version_id reference is required")
    return {key: value[key] for key in ("origin", "object_id", "version_id")}


class OverviewService:
    def __init__(self, knowledge):
        self.knowledge = knowledge
        self.db = knowledge.db
        self.universe = knowledge.universe
        self.root = local_path(knowledge.state_path).parent / "knowledge-overviews"

    def prepare(self, material_ref, representation_ref, *, scope, operation_id, spec,
                request_context=None, detail="overview", parent_acquisition_key=None, model_event_cursor=None):
        scope = normalize_scope(scope)
        if not operation_id or detail not in {"overview", "detailed"}:
            raise ValueError("operation_id and detail=overview|detailed are required")
        if normalize_scope(spec["scope"]) != scope:
            raise ValueError("Overview Run scope must match the bound request scope")
        if not spec.get("budget_group_id"):
            raise ValueError("Overview stages require the caller's shared budget_group_id")
        request = {"material_ref": _ref(material_ref),
                   "representation_ref": _ref(representation_ref) if representation_ref else None,
                   "spec": deepcopy(spec), "request_context": deepcopy(request_context), "detail": detail,
                   "version": VERSION}
        key = identity([scope, operation_id])
        with self.db.transaction(write=True, owner=("knowledge-overview", key)):
            row = self.db.execute("SELECT request_json FROM knowledge_overviews WHERE key=:key", {"key": key}).fetchone()
            if row:
                request["version"] = json.loads(row[0])["version"]
            if row and row[0] != encoded(request):
                raise UniverseConflict("conflict", "Overview operation already has a different request")
            if row is None:
                self.db.execute("""INSERT INTO knowledge_overviews
                    (key,scope_json,operation_id,request_json,parent_acquisition_key,model_event_cursor)
                    VALUES(:key,:scope,:operation,:request,:parent,:cursor)""",
                    dict(key=key, scope=encoded(scope), operation=operation_id, request=encoded(request),
                         parent=parent_acquisition_key, cursor=model_event_cursor))
        if row is not None:
            saved = self._row(operation_id, scope)
            result = json.loads(saved["result_json"]) if saved["result_json"] else {}
            if saved["status"] == "partial" and not result.get("overview_ref"):
                _, _, generation, _ = self._keys(request, scope)
                with operation_lock(self.knowledge.state_path, self.root / (generation + ".lock"),
                                    "knowledge-overview", generation) as check:
                    saved = self._row(operation_id, scope)
                    if saved["status"] == "partial":
                        self._recover_completed(saved, check)
        return self.get(operation_id, scope=scope)

    def _row(self, operation_id, scope, *, manifest=True):
        key = identity([normalize_scope(scope), operation_id])
        fields = "*" if manifest else "key,scope_json,operation_id,request_json,status,result_json"
        row = self.db.execute(f"SELECT {fields} FROM knowledge_overviews WHERE key=:key", {"key": key}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        return dict(row)

    def _stages(self, key, *, fields="*"):
        return [dict(row) for row in self.db.execute(f"""SELECT {fields} FROM knowledge_overview_stages
            WHERE task_key=:key ORDER BY level,position""", {"key": key})]

    def _stage_page(self, key, *, after=None, limit=100, level=None, state=None, fields="*"):
        """Keyset pages of the existing stages; field expressions are owner-only."""
        if not 1 <= limit <= 200:
            raise ValueError("Stage page limit must be 1..200")
        where, values = ["task_key=:key"], {"key": key, "limit": limit + 1}
        if after is not None:
            where.append("(level>:after_level OR (level=:after_level AND position>:after_position))")
            values.update(after_level=after["level"], after_position=after["position"])
        if level is not None:
            where.append("level=:level")
            values["level"] = level
        if state is not None:
            where.append({"pending": "output_json IS NULL AND error_json IS NULL",
                          "unrepresented": "kind='extract' AND output_json IS NULL"}[state])
        rows = [dict(row) for row in self.db.execute(f"""SELECT {fields} FROM knowledge_overview_stages
            WHERE {' AND '.join(where)} ORDER BY level,position LIMIT :limit""", values)]
        items = rows[:limit]
        return {"items": items, "next_after": {name: items[-1][name] for name in ("level", "position")}
                if len(rows) > limit else None}

    def _tail_progress(self, key, manifest):
        # Every material extract has one source range. Only unfinished ranges
        # need JSON arithmetic; completed inputs/outputs/specs stay in SQL.
        first = "(CAST(inputs_json AS jsonb)->0)" if self.db.dialect == "postgresql" else "json_extract(inputs_json,'$[0]')"
        remaining = f"{json_int(self.db.dialect, first, 'end')}-{json_int(self.db.dialect, first, 'start')}"
        stats = self.db.execute(f"""SELECT
            COUNT(CASE WHEN kind='extract' THEN 1 END) AS total_sections,
            COUNT(CASE WHEN kind='extract' AND output_json IS NOT NULL THEN 1 END) AS represented_sections,
            COALESCE(SUM(CASE WHEN kind='extract' AND output_json IS NULL THEN {remaining} ELSE 0 END),0) AS remaining_chars,
            COUNT(CASE WHEN kind='final' AND output_json IS NOT NULL THEN 1 END) AS final_count
            FROM knowledge_overview_stages WHERE task_key=:key""", {"key": key}).fetchone()
        sections, after = [], None
        while True:
            page = self._stage_page(key, after=after, state="unrepresented",
                fields="level,position,inputs_json,output_json")
            sections.extend(page["items"])
            after = page["next_after"]
            if after is None:
                break
        represented = manifest["total_chars"] - stats["remaining_chars"]
        complete = (stats["total_sections"] == stats["represented_sections"] and
                    not manifest["parsing"].get("next_parse_cursor"))
        synthesized = bool(stats["final_count"])
        from .overview_tail import coverage
        return {"status": "complete" if complete and synthesized and manifest["parsing"]["status"] == "ready" else "partial",
                "sections_complete": complete, "overview_complete": synthesized, "basis": "retained_original_ranges",
                "total_chars": manifest["total_chars"], "represented_chars": represented,
                "total_sections": stats["total_sections"], "represented_sections": stats["represented_sections"],
                "source_parsing": manifest["parsing"], **coverage(manifest, sections)}

    def get(self, operation_id, *, scope):
        from .control_state import HELD, reading_state
        selected = {name: json_text(self.db.dialect, "request_json", name)
                    for name in ("detail", "material_ref", "representation_ref")}
        selected.update(version=json_int(self.db.dialect, "request_json", "version"),
                        workspace_root=json_text(self.db.dialect, "request_json", "spec", "workspace_root"))
        columns = ",".join(f"{expression} AS {name}" for name, expression in selected.items())
        row = self.db.execute(f"""SELECT key,scope_json,status,result_json,{columns}
            FROM knowledge_overviews WHERE key=:key""",
            {"key": identity([normalize_scope(scope), operation_id])}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        result = json.loads(row["result_json"]) if row["result_json"] else {}
        from .files import MaterialFiles
        files = MaterialFiles(self.universe, self.knowledge.state_path, row["workspace_root"]) if row["workspace_root"] else None
        if files and result.get("overview_ref"):
            view = files.lookup(result["overview_ref"], view="overview")
            if view:
                result["overview_file"] = view
        native_created = json_bool(self.db.dialect, "n.outcome_json", "native_created")
        stages = self.db.execute(f"""SELECT s.run_task_id,{native_created} AS native_created,
            CASE WHEN s.output_json IS NULL THEN 0 ELSE 1 END AS completed
            FROM knowledge_overview_stages s LEFT JOIN knowledge_tasks n ON n.task_id=s.run_task_id
            WHERE s.task_key=:key ORDER BY s.level,s.position""", {"key": row["key"]}).fetchall()
        run_ids = [stage["run_task_id"] for stage in stages
                   if stage["run_task_id"] and stage["native_created"] in (None, True)]
        control = reading_state(self.knowledge, "overview", row["key"])
        held = control in HELD and row["status"] != "ready"
        return {"operation_id": operation_id, "scope": json.loads(row["scope_json"]),
                "status": row["status"], "detail": row["detail"], "generation_version": row["version"],
                "material_ref": json.loads(row["material_ref"]),
                "representation_ref": json.loads(row["representation_ref"]) if row["representation_ref"] else None,
                "overview_ref": None, "summary": None, "coverage": None,
                "run_ids": list(dict.fromkeys(run_ids)),
                "completed_stages": sum(stage["completed"] for stage in stages),
                "total_stages": len(stages), **result,
                **({"status": control, "waiting_reason": "user_" + control} if held else {})}

    def pending(self):
        from .control_state import reading_state_sql
        rows = self.db.execute(f"""SELECT operation_id,scope_json FROM knowledge_overviews t
            WHERE status IN ('pending','running','waiting','paused')
              AND {reading_state_sql(self.db.dialect, 'overview')}='active' ORDER BY rowid""")
        return [{"operation_id": row[0], "scope": json.loads(row[1])} for row in rows]

    def _update(self, key, *, status, result=None):
        published = status in {"ready", "partial"} and result is not None and bool(result.get("overview_ref"))
        # Completion order, unlike request creation order, freezes a map's
        # published set. Allocate under the domain owner lock so concurrent
        # PostgreSQL completions cannot commit below an already observed cut.
        owners = (("knowledge-overview-completion", "sequence"),) if published else ()
        completion = (",completion_seq=COALESCE(completion_seq,"
                      "(SELECT COALESCE(MAX(completion_seq),0)+1 FROM knowledge_overviews))") if published else ""
        with self.db.transaction(write=True, owner=("knowledge-overview", key), owners=owners):
            self.db.execute(f"UPDATE knowledge_overviews SET status=:status,result_json=:result{completion} WHERE key=:key",
                            dict(key=key, status=status, result=encoded(result) if result is not None else None))

    @staticmethod
    def _keys(request, scope):
        source = identity([request["material_ref"], request["representation_ref"]])
        context = identity(request["request_context"])
        generation = identity([scope, source, context, request["version"]])
        return source, context, generation, identity([generation, request["detail"]])

    def _files(self, request):
        from .files import MaterialFiles
        # The owner-bound RunSpec already freezes the user root. A restarted
        # worker must not need a live Harness just to retain a completed view.
        root = request["spec"].get("workspace_root")
        return MaterialFiles(self.universe, self.knowledge.state_path, root) if root else None

    def _retain_view(self, request, scope, result, *, publication=None, record=None):
        files = self._files(request)
        ref = result.get("overview_ref")
        if not files or not ref:
            return result
        try:
            if files.lookup(ref, view="overview"):
                return result
            if record is None:
                data, offset = bytearray(), 0
                while True:
                    page = self.universe.read(ref, scope=scope, offset=offset, limit=1024 * 1024,
                                              include_object=offset == 0)
                    if offset == 0:
                        publication = page["object"]
                    data.extend(base64.b64decode(page["data_base64"], validate=True))
                    if page["next_offset"] is None:
                        break
                    offset = page["next_offset"]
                record = json.loads(data)
            source_scope = self._source_scope(request, request["material_ref"], scope)
            files.publish_view(publication, _markdown(record, ref, bindings=files), scope=source_scope)
        except UniverseConflict as error:
            if error.code != "file_conflict":
                raise
            return {**result, "file_error": {"code": error.code, "message": str(error)}}
        return result

    def resume(self, operation_id, *, scope):
        from .control_state import reading_state
        row = self._row(operation_id, scope, manifest=False)
        request, scope = json.loads(row["request_json"]), json.loads(row["scope_json"])
        result = json.loads(row["result_json"]) if row["result_json"] else {}
        recover_completed = row["status"] == "partial" and not result.get("overview_ref")
        if row["status"] in TERMINAL and not recover_completed:
            retained = self._retain_view(request, scope, result)
            if retained != result:
                self._update(row["key"], status=row["status"], result=retained)
            return self.get(operation_id, scope=scope)
        _, _, generation, publication_key = self._keys(request, scope)
        with operation_lock(self.knowledge.state_path, self.root / (generation + ".lock"),
                            "knowledge-overview", generation) as check:
            row = self._row(operation_id, scope)
            if reading_state(self.knowledge, "overview", row["key"]) != "active":
                return self.get(operation_id, scope=scope)
            if row["status"] == "partial":
                self._recover_completed(row, check)
                row = self._row(operation_id, scope)
            if row["status"] in TERMINAL:
                return self.get(operation_id, scope=scope)
            published = self.db.execute("SELECT result_json FROM knowledge_overview_publications WHERE key=:key",
                                        {"key": publication_key}).fetchone()
            if published is None:
                source_key, context_key, _, _ = self._keys(request, scope)
                visible, values = scope_filter(self.db.dialect, "scope_json", scope, exact_scope=self.knowledge.exact_scope)
                candidates = self.db.execute(f"""SELECT key,scope_json,result_json FROM knowledge_overview_publications
                    WHERE {visible} AND source_key=:source AND context_key=:context AND detail=:detail
                    ORDER BY key""", {**values, "source": source_key, "context": context_key,
                                      "detail": request["detail"]})
                published = next((candidate for candidate in candidates if candidate["key"] ==
                    self._keys(request, json.loads(candidate["scope_json"]))[-1]), None)
            if published:
                result = self._retain_view(request, scope, {**json.loads(published["result_json"]), "reused": True})
                check()
                self._update(row["key"], status="ready", result=result)
                return self.get(operation_id, scope=scope)
            if row["manifest_json"] is None:
                try:
                    manifest, stages = self._plan(request, scope, generation)
                except (ValueError, UnicodeError) as error:
                    check()
                    self._update(row["key"], status="unavailable", result={"error": str(error)})
                    return self.get(operation_id, scope=scope)
                check()
                with self.db.transaction(write=True, owner=("knowledge-overview", row["key"])):
                    self.db.execute("UPDATE knowledge_overviews SET manifest_json=:manifest WHERE key=:key",
                                    dict(key=row["key"], manifest=encoded(manifest)))
                    self._save_stages(row["key"], stages)
                row["manifest_json"] = encoded(manifest)
            manifest = json.loads(row["manifest_json"])
            if manifest.get("tail"):
                return self._resume_tail(row, request, scope, generation, publication_key, manifest, check)
            if manifest.get("collection", {}).get("format") in {2, 3}:
                from .collection_batches import resume_sources
                try:
                    advancing = resume_sources(self, row["key"], request, scope, generation, manifest, check)
                except (ValueError, UnicodeError) as error:
                    self._update(row["key"], status="partial", result={"error": str(error),
                        "coverage": self._coverage(manifest, self._stages(row["key"]))})
                    return self.get(operation_id, scope=scope)
                if advancing:
                    return self.get(operation_id, scope=scope)
            if manifest.get("collection", {}).get("phase") not in {None, "ready"}:
                from .collection_overview import advance
                stages = self._stages(row["key"])
                added = advance(self, request, scope, generation, manifest, len(stages))
                check()
                with self.db.transaction(write=True, owner=("knowledge-overview", row["key"])):
                    self.db.execute("UPDATE knowledge_overviews SET manifest_json=:manifest WHERE key=:key",
                                    {"key": row["key"], "manifest": encoded(manifest)})
                    self._save_stages(row["key"], added)
                self._update(row["key"], status="pending", result={"coverage": self._coverage(manifest, self._stages(row["key"]))})
                return self.get(operation_id, scope=scope)
            pending = self._stage_page(row["key"], state="pending", limit=1)["items"]
            if pending:
                if not self._advance(row["key"], request, manifest, pending[0], check):
                    return self.get(operation_id, scope=scope)
                if self._stage_page(row["key"], state="pending", limit=1, fields="level,position")["items"]:
                    return self.get(operation_id, scope=scope)
            if reading_state(self.knowledge, "overview", row["key"]) != "active":
                return self.get(operation_id, scope=scope)
            stages = self._stages(row["key"])
            errors = [json.loads(stage["error_json"]) for stage in stages if stage["error_json"]]
            if errors:
                self._update(row["key"], status="partial", result={"errors": errors,
                    "coverage": self._coverage(manifest, stages)})
            elif stages[-1]["kind"] == "final":
                self._publish(row["key"], request, scope, manifest, stages, publication_key, check)
            else:
                try:
                    next_stages = self._merge_plan(request, manifest, generation, stages)
                except ValueError as error:
                    self._update(row["key"], status="partial", result={"error": str(error),
                        "coverage": self._coverage(manifest, stages)})
                else:
                    check()
                    with self.db.transaction(write=True, owner=("knowledge-overview", row["key"])):
                        self._save_stages(row["key"], next_stages)
                    self._update(row["key"], status="pending")
                    self._start_planned(row["key"], request, manifest, check)
        return self.get(operation_id, scope=scope)

    def _resume_tail(self, row, request, scope, generation, publication_key, manifest, check):
        from .control_state import reading_state
        key, operation_id = row["key"], row["operation_id"]

        def update_progress():
            current = self._row(operation_id, scope, manifest=False)
            result = json.loads(current["result_json"] or "{}")
            self._update(key, status=current["status"], result={**result, "coverage": self._tail_progress(key, manifest)})

        pending = self._stage_page(key, state="pending", limit=1)["items"]
        if pending:
            collected = self._advance(key, request, manifest, pending[0], check)
            update_progress()
            if not collected or self._stage_page(key, state="pending", limit=1, fields="level,position")["items"]:
                return self.get(operation_id, scope=scope)
        if reading_state(self.knowledge, "overview", key) != "active":
            return self.get(operation_id, scope=scope)
        errors = [json.loads(row[0]) for row in self.db.execute("""SELECT error_json FROM knowledge_overview_stages
            WHERE task_key=:key AND error_json IS NOT NULL ORDER BY level,position""", {"key": key})]
        if errors:
            self._update(key, status="partial", result={"errors": errors, "coverage": self._tail_progress(key, manifest)})
            return self.get(operation_id, scope=scope)
        last = self.db.execute("""SELECT level,kind FROM knowledge_overview_stages WHERE task_key=:key
            ORDER BY level DESC,position DESC LIMIT 1""", {"key": key}).fetchone()
        if last["kind"] == "final":
            # Complete provenance is assembled once for publication, not on
            # every native poll or source-continuation step.
            stages = self._stages(key, fields="stage_id,level,position,kind,inputs_json,output_json")
            self._publish(key, request, scope, manifest, stages, publication_key, check)
        else:
            from .overview_tail import advance
            # Collecting a completed model result can finish this level, but
            # another original-source window belongs to the next owner turn.
            if pending and manifest["parsing"].get("next_parse_cursor") and not manifest["tail"].get("failure"):
                return self.get(operation_id, scope=scope)
            if advance(self, key, request, generation, manifest, check):
                return self.get(operation_id, scope=scope)
            stages, after = [], None
            while True:
                page = self._stage_page(key, level=last["level"], after=after,
                    fields="stage_id,level,position,kind,inputs_json,output_json")
                stages.extend(page["items"])
                after = page["next_after"]
                if after is None:
                    break
            try:
                next_stages = self._merge_plan(request, manifest, generation, stages)
            except ValueError as error:
                self._update(key, status="partial", result={"error": str(error), "coverage": self._tail_progress(key, manifest)})
            else:
                check()
                with self.db.transaction(write=True, owner=("knowledge-overview", key)):
                    self._save_stages(key, next_stages)
                self._update(key, status="pending")
                self._start_planned(key, request, manifest, check)
                update_progress()
        return self.get(operation_id, scope=scope)

    def _start_planned(self, key, request, manifest, check):
        """Start at most one stage after deterministic planning, then yield."""
        from .control_state import reading_state
        if reading_state(self.knowledge, "overview", key) == "active":
            pending = self._stage_page(key, state="pending", limit=1)["items"]
            if pending:
                self._advance(key, request, manifest, pending[0], check)

    def _recover_completed(self, row, check):
        """Revalidate retained completed outputs; do not resubmit failed Runs."""
        request = json.loads(row["request_json"])
        neutral = request["request_context"] is None and request["version"] >= 2
        stages = self.db.execute("""SELECT * FROM knowledge_overview_stages WHERE task_key=:key
            AND error_json IS NOT NULL AND output_json IS NULL ORDER BY level,position""", {"key": row["key"]})
        for stage in stages:
            error = json.loads(stage["error_json"])
            if error.get("run_status") != "completed" or not stage["run_task_id"]:
                continue
            observed = self.knowledge.collect(stage["run_task_id"])
            if observed["status"] != "completed":
                continue
            try:
                output = self._decode(observed["snapshot"], stage, neutral=neutral)
            except ValueError:
                continue
            self._save_output(row["key"], stage, {**output, "run_id": observed["run_id"],
                "result_ref": observed["result_ref"], "reused": True}, check)

    def _body(self, request, manifest, inputs, kind="extract"):
        from .model_view import overview_input
        context = request["request_context"]
        if isinstance(context, list):
            context = [{"type": block["type"], "native_context_index": index}
                       if isinstance(block, dict) and block.get("type") not in {None, "text"} else block
                       for index, block in enumerate(context)]
        # Extract coverage belongs to the frozen source inputs, not changing
        # discovery or continuation counters.
        parsing = ({"basis": "collection_members"}
                   if kind == "extract" and manifest.get("collection", {}).get("format") in {2, 3}
                   else {"basis": "retained_original_ranges"} if kind == "extract" and manifest.get("tail")
                   else manifest["parsing"])
        return overview_input({"source": manifest["source"], "parsing": parsing,
                "request_context": context, "inputs": inputs})

    @staticmethod
    def _native_context(request):
        context = request["request_context"]
        return ([deepcopy(block) for block in context if isinstance(block, dict) and block.get("type") not in {None, "text"}]
                if isinstance(context, list) else [])

    def _fits(self, request, manifest, inputs, kind="extract"):
        return size(kind, request["detail"] if kind == "final" else "detailed", manifest["output_chars"],
                    self._body(request, manifest, inputs, kind), version=request["version"]) <= manifest["input_bound"]

    def _source_scope(self, request, ref, scope):
        from .session_sources import source_scope
        session_id = request["spec"]["domain"].get("session_id")
        saved_scope = source_scope(self.knowledge, scope, session_id, ref) if session_id else None
        return saved_scope or scope

    def _source(self, request, ref, scope, **page):
        return self.universe.read(ref, scope=self._source_scope(request, ref, scope), **page)

    def _plan(self, request, scope, generation):
        original = self._source(request, request["material_ref"], scope, limit=1)["object"]
        if request["representation_ref"] is None:
            if original["kind"] == "material" and original.get("metadata", {}).get("collection"):
                from .collection_overview import plan
                return plan(self, request, original), []
            raise ValueError("No parsed text is available; the original reference is retained")
        parsed = self._source(request, request["representation_ref"], scope, limit=1)["object"]
        if not any(item.get("ref") == request["material_ref"] for item in parsed.get("sources", [])):
            raise ValueError("Parsed view does not cite the selected material version")
        if not parsed["media_type"].startswith("text/"):
            raise ValueError("Overview requires a parsed UTF-8 text view")
        manifest = {"source": {"material_ref": original["ref"], "representation_ref": parsed["ref"],
                       "title": parsed["title"], "kind": original["kind"], "scope": original["scope"],
                       "representation_scope": parsed["scope"],
                       "material_sha256": original["sha256"], "parsed_sha256": parsed["sha256"],
                       "sources": original["sources"], "metadata": original["metadata"]},
                    "parsing": parsed["metadata"].get("parsing", {"status": "not_reported"}),
                    "units": parsed["metadata"].get("units", [])}
        from .overview_tail import anchor, begin
        begin(self, manifest, parsed, scope=request["spec"]["scope"])
        self._limits(request, manifest)
        source_anchor = anchor(manifest, manifest["tail"]["parts"][0]) if manifest.get("tail") else None
        sections, chars = self._text_sections(request, manifest, parsed["ref"], scope, source_anchor)
        manifest.update(total_chars=chars, total_sections=len(sections))
        stages = [self._stage(generation, "extract", 0, index, [section]) for index, section in enumerate(sections)]
        return manifest, stages

    def _limits(self, request, manifest):
        capacity = input_capacity(request["spec"])
        manifest.update(input_capacity=capacity, input_measure="conservative_utf8_bytes",
                        input_bound=capacity if capacity is not None else 100000, output_chars=1000)
        if self._native_context(request):
            manifest["input_measure"] = "conservative_utf8_bytes_excluding_native_media"
        overhead = size("extract", "detailed", 1000, self._body(request, manifest, []), version=request["version"])
        available = manifest["input_bound"] - overhead - 512
        if available < 512:
            raise ValueError("Selected model capacity cannot hold the actual request context and a material range")
        manifest["output_chars"] = min(6000, available // 8)
        if not self._fits(request, manifest, []):
            raise ValueError("Selected model capacity cannot hold the material instructions")

    def _text_sections(self, request, manifest, ref, scope, anchor=None, section_prefix="section"):
        anchor = anchor or {}
        sections, decoder, buffer, offset, start_byte, start_char = [], codecs.getincrementaldecoder("utf-8")(), "", 0, 0, 0
        has_text = False
        while True:
            page = self._source(request, ref, scope, offset=offset, limit=65536, include_object=False)
            final = page["next_offset"] is None
            buffer += decoder.decode(base64.b64decode(page["data_base64"], validate=True), final=final)
            has_text = has_text or bool(buffer.strip())
            while buffer:
                section = {**anchor, "id": f"{section_prefix}:{len(sections)}", "start": start_char, "end": start_char + len(buffer), "text": buffer}
                if not final and self._fits(request, manifest, [section]):
                    break
                low, high = 0, len(buffer)
                while low < high:
                    middle = (low + high + 1) // 2
                    trial = {**section, "end": start_char + middle, "text": buffer[:middle],
                             "byte_start": start_byte, "byte_end": start_byte + len(buffer[:middle].encode("utf-8"))}
                    if self._fits(request, manifest, [trial]):
                        low = middle
                    else:
                        high = middle - 1
                if not low:
                    raise ValueError("Selected model cannot hold a source range")
                # Preserve complete paragraphs where possible, without losing
                # separators, preambles, code blocks or a trailing short range.
                end = low
                if low < len(buffer):
                    boundary = buffer.rfind("\n\n", low // 2, low)
                    if boundary >= 0:
                        end = boundary + 2
                end_byte = start_byte + len(buffer[:end].encode("utf-8"))
                sections.append({**anchor, "id": section["id"], "start": start_char, "end": start_char + end,
                                 "byte_start": start_byte, "byte_end": end_byte})
                start_byte, start_char, buffer = end_byte, start_char + end, buffer[end:]
            if final:
                break
            offset = page["next_offset"]
        if not sections or not has_text:
            raise ValueError("Parsed text is empty; no semantic overview was generated")
        return sections, start_char

    @staticmethod
    def _stage(generation, kind, level, position, inputs, detail="detailed"):
        return {"stage_id": f"{kind}:{level}:{position}", "kind": kind, "level": level, "position": position,
                "inputs": inputs, "cache_key": identity([generation, kind, inputs, detail])}

    def _save_stages(self, key, stages):
        for stage in stages:
            self.db.execute("""INSERT INTO knowledge_overview_stages
                (task_key,stage_id,level,position,kind,inputs_json,cache_key,output_json)
                VALUES(:key,:stage_id,:level,:position,:kind,:inputs,:cache_key,:output)
                ON CONFLICT(task_key,stage_id) DO NOTHING""",
                {**stage, "key": key, "inputs": encoded(stage["inputs"]),
                 "output": encoded(stage["retained_output"]) if stage.get("retained_output") is not None else None})

    def _stage_inputs(self, request, stage):
        inputs = json.loads(stage["inputs_json"])
        if stage["kind"] != "extract":
            return inputs
        result = []
        for source in inputs:
            section = {name: value for name, value in source.items() if not name.startswith("_")}
            if not section.get("unread") and section.get("structure") is None:
                ref = section.get("representation_ref", request["representation_ref"])
                scope = section.get("scope", request["spec"]["scope"])
                data = bytearray()
                offset, end = section["byte_start"], section["byte_end"]
                while offset < end:
                    page = self._source(request, ref, scope, offset=offset, limit=min(65536, end - offset),
                                        include_object=False)
                    content = base64.b64decode(page["data_base64"], validate=True)
                    if not content:
                        raise ValueError("Parsed source range is no longer readable")
                    data.extend(content)
                    offset += len(content)
                section["text"] = data.decode("utf-8")
            result.append(section)
        return result

    def _advance(self, key, request, manifest, stage, check):
        """Return true only after collecting already admitted or cached work."""
        from .execution import model_preparation, register_reading
        cached = self.db.execute("SELECT output_json FROM knowledge_overview_cache WHERE key=:key",
                                 {"key": stage["cache_key"]}).fetchone()
        if cached and stage["spec_json"] is None:
            self._save_output(key, stage, {**json.loads(cached[0]), "reused": True}, check)
            return True
        cursor = lambda: self.db.execute("SELECT model_event_cursor FROM knowledge_overviews WHERE key=:key",
                                        {"key": key}).fetchone()[0]
        if stage["spec_json"] is None:
            inputs = self._stage_inputs(request, stage)
            with model_preparation(self.knowledge, request, cursor) as selected:
                spec, task_id = self._prepare_stage(key, selected, manifest, stage, inputs, check)
                register_reading(self.knowledge, spec, cursor)
        else:
            spec, task_id = json.loads(stage["spec_json"]), stage["run_task_id"]
            register_reading(self.knowledge, spec, cursor)
        admitted = self.db.execute("SELECT acknowledged FROM knowledge_tasks WHERE task_id=:task",
                                   {"task": task_id}).fetchone()
        self.knowledge.submit(task_id, spec, operation_id=task_id + ":create")
        observed = self.knowledge.collect(task_id)
        snapshot = observed["snapshot"]
        check()
        if observed["status"] not in {"completed", "failed", "cancelled"}:
            self._update(key, status="paused" if observed["status"] == "paused" else
                         "waiting" if observed["status"] == "waiting" else "running",
                         result={"waiting_reason": snapshot.get("waiting_reason")})
            return False
        try:
            if observed["status"] != "completed":
                raise ValueError((observed.get("error") or {}).get("message") or "Knowledge task ended with " + observed["status"])
            output = self._decode(snapshot, stage, neutral=request["request_context"] is None and request["version"] >= 2)
        except ValueError as error:
            detail = {"stage_id": stage["stage_id"], "run_id": observed["run_id"], "message": str(error),
                      "run_status": observed["status"], "result_ref": observed["result_ref"]}
            if observed.get("native_created") is False:
                detail.update(native_created=False, planned_run_id=observed["planned_run_id"])
            with self.db.transaction(write=True, owner=("knowledge-overview", key)):
                self.db.execute("""UPDATE knowledge_overview_stages SET error_json=:error
                    WHERE task_key=:key AND stage_id=:stage""", dict(key=key, stage=stage["stage_id"], error=encoded(detail)))
            # The collection owner combines independent extract outcomes.
            # A terminal parent here would strand accepted siblings on restart.
            if not (stage["kind"] == "extract" and manifest.get("collection", {}).get("format") in {2, 3}):
                self._update(key, status="cancelled" if observed["status"] == "cancelled" else "partial",
                             result={"errors": [detail], "coverage": self._tail_progress(key, manifest) if manifest.get("tail")
                                     else self._coverage(manifest, self._stages(key))})
            return False
        self._save_output(key, stage, {**output, "run_id": spec["run_id"], "result_ref": observed["result_ref"],
                          "reused": False}, check)
        return bool(admitted and admitted[0])

    def _prepare_stage(self, key, request, manifest, stage, inputs, check):
        from .execution import configure, context_message, prepare_workspace, working_context
        spec = {k: deepcopy(v) for k, v in request["spec"].items() if k != "messages"}
        spec.setdefault("working_directory", ".")
        configure(self.knowledge, spec)
        spec.pop("run_id", None)
        spec["domain"] = {k: v for k, v in spec["domain"].items() if k not in {"kind", "id"}}
        work = working_context(spec)
        execution_key = identity([spec, manifest["output_chars"], work]) if work else identity([
            {k: v for k, v in spec.items() if k not in {"tools", "external_tools"}}, manifest["output_chars"]])
        from .control_state import reading_state_sql
        shared = self.db.execute(f"""SELECT s.run_task_id,s.spec_json FROM knowledge_overview_stages s
            JOIN knowledge_overviews o ON o.key=s.task_key
            WHERE s.cache_key=:cache AND s.execution_key=:execution AND s.error_json IS NULL
              AND s.spec_json IS NOT NULL AND o.status IN ('pending','running','waiting','paused')
              AND {reading_state_sql(self.db.dialect, 'overview', 'o')}='active'
            ORDER BY s.task_key LIMIT 1""", dict(cache=stage["cache_key"], execution=execution_key)).fetchone()
        task_id = "knowledge-overview:" + identity([stage["cache_key"], execution_key, key])
        detail = request["detail"] if stage["kind"] == "final" else "detailed"
        spec.update(run_id=task_id, domain={**spec["domain"], "kind": "research_task", "id": task_id},
                    messages=[
            {"message_id": task_id + ":role", "role": "system", "content": [{"type": "text",
                "text": prompt(stage["kind"], detail, manifest["output_chars"], version=request["version"])}]},
            {"message_id": task_id + ":source", "role": "user", "content": [{"type": "text",
                "text": encoded(self._body(request, manifest, inputs, stage["kind"]))}, *self._native_context(request)]},
        ])
        if work:
            spec["messages"].append(context_message(task_id, work))
        if shared:
            task_id, spec = shared["run_task_id"], json.loads(shared["spec_json"])
        else:
            sequence = self.db.execute("SELECT rowid FROM knowledge_overviews WHERE key=:key", {"key": key}).fetchone()[0]
            prepare_workspace(spec, f"overview-{sequence:06d}/{stage['kind']}-{stage['level']}-{stage['position']}")
        check()
        with self.db.transaction(write=True, owner=("knowledge-overview", key)):
            self.db.execute("""UPDATE knowledge_overview_stages SET run_task_id=:task,spec_json=:spec,execution_key=:execution
                WHERE task_key=:key AND stage_id=:stage""",
                dict(key=key, stage=stage["stage_id"], task=task_id, spec=encoded(spec), execution=execution_key))
        return spec, task_id

    @staticmethod
    def _decode(snapshot, stage, *, neutral=False):
        content = (snapshot.get("result") or {}).get("content", [])
        text = "\n".join(block["text"] for block in content if block.get("type") == "text").strip()
        if text.startswith("```") and text.endswith("```"):
            text = text.split("\n", 1)[-1].rsplit("```", 1)[0].strip()
        try:
            value = json.loads(text)
        except ValueError as error:
            raise ValueError("Run did not return a JSON material representation") from error
        if (not isinstance(value, dict) or not isinstance(value.get("overview"), str) or not value["overview"].strip()
                or not isinstance(value.get("request_view"), str)):
            raise ValueError("Run omitted a nonempty overview or the separate request_view")
        inputs = json.loads(stage["inputs_json"])
        expected = [item["id"] for item in inputs]
        covered = value.get("covered_inputs")
        if (not isinstance(covered, list) or not all(isinstance(item, str) for item in covered)
                or len(covered) != len(set(covered))):
            raise ValueError("Run did not represent every supplied source input exactly once")
        # Older fusion inputs called both batch IDs and provenance anchors `id`.
        # Anchors may accompany all required batches, but never replace one.
        anchors = {source.get("source_id", source.get("id")) for item in inputs
                   for source in item.get("sources", [])} if stage["kind"] in {"merge", "final"} else set()
        if not set(expected).issubset(covered) or set(covered) - set(expected) - anchors:
            raise ValueError("Run did not represent every supplied source input exactly once")
        return {**{key: value[key] for key in ("overview", "request_view")}, "covered_inputs": expected,
                **(decode_identity(value) if neutral else {})}

    def _save_output(self, key, stage, output, check):
        check()
        with self.db.transaction(write=True, owner=("knowledge-overview", key)):
            self.db.execute("""UPDATE knowledge_overview_stages SET output_json=:output,error_json=NULL
                WHERE task_key=:key AND stage_id=:stage""", dict(key=key, stage=stage["stage_id"], output=encoded(output)))
            self.db.execute("""INSERT INTO knowledge_overview_cache(key,output_json) VALUES(:key,:output)
                ON CONFLICT(key) DO NOTHING""", dict(key=stage["cache_key"], output=encoded(output)))
        self._update(key, status="pending")

    def _merge_plan(self, request, manifest, generation, stages):
        level = max(stage["level"] for stage in stages)
        inputs = []
        for stage in stages:
            if stage["level"] == level:
                output = json.loads(stage["output_json"])
                item = {"id": stage["stage_id"], "overview": output["overview"], "request_view": output["request_view"],
                        **identity_fields(output)}
                if manifest.get("collection") and stage["kind"] == "extract":
                    item["sources"] = [{"source_id": source["id"],
                                        **{name: source[name] for name in ("path", "unread") if name in source}}
                                       for source in json.loads(stage["inputs_json"])]
                elif manifest.get("tail") and stage["kind"] == "extract":
                    item["sources"] = [{"source_id": source["id"], **{name: source[name] for name in
                        ("material_ref", "representation_ref", "scope", "source_range", "start", "end", "byte_start", "byte_end")}}
                        for source in json.loads(stage["inputs_json"])]
                inputs.append(item)
        # One completed detailed reading needs no second interpretation.
        # Collection outputs assembled from retained overviews have no Run
        # receipt of their own and still follow the normal fusion plan.
        if (request["detail"] == "detailed" and len(inputs) == 1
                and output.get("run_id") and output.get("result_ref")):
            final = self._stage(generation, "final", level + 1, 0, inputs, request["detail"])
            final["retained_output"] = {**output, "covered_inputs": [inputs[0]["id"]], "reused": True}
            return [final]
        if self._fits(request, manifest, inputs, "final"):
            return [self._stage(generation, "final", level + 1, 0, inputs, request["detail"])]
        groups, group = [], []
        for item in inputs:
            if group and not self._fits(request, manifest, [*group, item], "merge"):
                groups.append(group)
                group = []
            if not self._fits(request, manifest, [item], "merge"):
                raise ValueError("Completed section is too large for the selected model's fusion capacity")
            group.append(item)
        if group:
            groups.append(group)
        if len(groups) >= len(inputs):
            raise ValueError("Selected model capacity cannot combine two completed sections")
        return [self._stage(generation, "merge", level + 1, i, group) for i, group in enumerate(groups)]

    @staticmethod
    def _coverage(manifest, stages):
        sections = [stage for stage in stages if stage["kind"] == "extract"]
        complete = [stage for stage in sections if stage["output_json"] is not None]
        chars = sum(item["end"] - item["start"] for stage in complete for item in json.loads(stage["inputs_json"]))
        synthesized = any(stage["kind"] == "final" and stage["output_json"] is not None for stage in stages)
        complete_source = not (manifest.get("collection") or manifest.get("tail")) or manifest["parsing"]["status"] == "ready"
        complete_sections = len(complete) == len(sections) and chars == manifest["total_chars"]
        if manifest.get("tail"):
            complete_sections = complete_sections and not manifest["parsing"].get("next_parse_cursor")
        from .overview_tail import coverage
        return {"status": "complete" if complete_sections and synthesized and complete_source else "partial",
                "sections_complete": complete_sections, "overview_complete": synthesized,
                "basis": "collection_members" if manifest.get("collection") else
                         "retained_original_ranges" if manifest.get("tail") else "selected_parsed_text",
                "total_chars": manifest["total_chars"], "represented_chars": chars,
                "total_sections": len(sections), "represented_sections": len(complete),
                "source_parsing": manifest["parsing"],
                **(coverage(manifest, sections) if manifest.get("tail") else {})}

    def _publish(self, key, request, scope, manifest, stages, publication_key, check):
        final = json.loads(stages[-1]["output_json"])
        coverage = self._coverage(manifest, stages)
        partial_source = manifest["parsing"].get("status") not in {"ready", "not_reported"}
        status = "partial" if partial_source else "ready"
        source_key, context_key, _, _ = self._keys(request, scope)
        identity_result = identity_fields(final) if request["request_context"] is None and request["version"] >= 2 else {}
        sections = [{**json.loads(stage["inputs_json"])[0], **json.loads(stage["output_json"])}
                    for stage in stages if stage["kind"] == "extract"]
        collection = manifest.get("collection")
        members = collection.get("members", []) if collection else []
        member_refs, containers = [], []
        batched_collection = collection and collection.get("format") in {2, 3}
        if batched_collection:
            from .collection_tail import publication as collection_publication
            members, sections, member_refs, containers = collection_publication(stages)
        units_by_path = {member["path"]: member.get("units", []) for member in members}
        source_parts = manifest.get("tail", {}).get("parts", [])
        parts = {encoded(part["representation_ref"]): part for part in source_parts if part["representation_ref"]}
        for section in sections:
            for source in section.get("inputs", [section]):
                if batched_collection:
                    continue
                if parts:
                    from .overview_tail import locations
                    source["locations"] = locations(parts[encoded(source["representation_ref"])], source)
                    continue
                units = units_by_path.get(source.get("path"), []) if collection else manifest["units"]
                source["locations"] = [unit for unit in units
                                       if unit["end"] > source["start"] and unit["start"] < source["end"]]
        record = {"schema": "aros.knowledge-overview", "schema_version": request["version"],
                  "source": manifest["source"], "request_context": request["request_context"],
                  "context_key": context_key, "detail": request["detail"], "coverage": coverage,
                  "overview": final["overview"], "request_view": final["request_view"], "sections": sections, **identity_result,
                  "stages": [{"id": stage["stage_id"], **json.loads(stage["output_json"])} for stage in stages],
                  "planning": {k: manifest[k] for k in ("input_capacity", "input_measure", "output_chars")}}
        references = [request["material_ref"]]
        if request["representation_ref"] is not None:
            references.append(request["representation_ref"])
        if manifest.get("collection"):
            record["collection"] = {"members": members}
            if containers:
                record["collection"]["containers"] = containers
            references.extend(member[name] for member in members
                              for name in ("material_ref", "representation_ref", "overview_ref") if member.get(name))
            references.extend(member_refs)
        if parts:
            record["representations"] = source_parts
            references.extend(part["representation_ref"] for part in parts.values())
        references = list({encoded(ref): ref for ref in references}.values())
        check()
        publication = self.universe.publish(command_id="knowledge-overview:" + identity(record),
            scope=scope if scope.get("project_id") else manifest["source"]["scope"],
            kind="material_overview", title=identity_result.get("material_identity", {}).get("title", manifest["source"]["title"]),
            text=encoded(record),
            media_type="application/json", metadata={"material_ref": request["material_ref"],
                "representation_ref": request["representation_ref"], "summary": final["overview"],
                "context_key": context_key, "detail": request["detail"], "coverage": coverage,
                "generation_version": request["version"],
                **({"request_context": None, **identity_result} if request["request_context"] is None else {})},
            sources=[{"ref": ref} for ref in references],
            relations=[{"predicate": "derived_from", "target": request["material_ref"]},
                       *([{"predicate": "represents", "target": part["representation_ref"]} for part in parts.values()]
                         if parts else [{"predicate": "represents", "target": request["representation_ref"]}]
                         if request["representation_ref"] is not None else [])])
        outputs = [json.loads(stage["output_json"]) for stage in stages]
        result = {"overview_ref": publication["ref"], "summary": final["overview"], "request_view": final["request_view"],
                  "material_ref": request["material_ref"], "representation_ref": request["representation_ref"],
                  "coverage": coverage, "context_key": context_key, "reused": False, **identity_result,
                  "generation_version": request["version"],
                  **({"error": manifest["tail"]["failure"]} if manifest.get("tail", {}).get("failure") else {}),
                  "source_run_ids": list(dict.fromkeys(run for output in outputs
                      for run in ([output["run_id"]] if output.get("run_id") else output.get("source_run_ids", []))))}
        check()
        if status == "ready":
            with self.db.transaction(write=True, owner=("knowledge-overview", key)):
                self.db.execute("""INSERT INTO knowledge_overview_publications
                    (key,scope_json,source_key,material_key,representation_key,context_key,detail,result_json)
                    VALUES(:key,:scope,:source,:material,:representation,:context,:detail,:result) ON CONFLICT(key) DO NOTHING""",
                    dict(key=publication_key, scope=encoded(scope), source=source_key, context=context_key,
                         material=identity(request["material_ref"]), representation=identity(request["representation_ref"]),
                         detail=request["detail"], result=encoded(result)))
        result = self._retain_view(request, scope, result, publication=publication, record=record)
        check()
        self._update(key, status=status, result=result)

    def _annotation(self, item, ref, scope):
        meta = item.get("metadata", {})
        material = meta.get("material_ref", item.get("ref"))
        parsed = meta.get("representation_ref")
        if parsed is not None:
            field, source = "source_key", identity([material, parsed])
        elif item.get("kind") == "representation":
            field, source = "representation_key", identity(item["ref"])
        else:
            field, source = "material_key", identity(material)
        visible, values = scope_filter(self.db.dialect, "scope_json", normalize_scope(scope),
                                       exact_scope=self.knowledge.exact_scope)
        exact = " AND ".join(
            f"{json_text(self.db.dialect, 'result_json', 'overview_ref', key)}=:ref_{key}" for key in ref)
        row = self.db.execute(f"""SELECT context_key,detail,result_json FROM knowledge_overview_publications
            WHERE {visible} AND {field}=:source AND {exact} LIMIT 1""",
            {**values, "source": source, **{"ref_" + key: value for key, value in ref.items()}}).fetchone()
        if row is not None:
            return {**json.loads(row["result_json"]), "context_key": row["context_key"], "detail": row["detail"]}
        # Imported and partial publications need not have a local reuse-cache row.
        # Immutable metadata carries the summary without reading all source sections.
        return self.universe.read(ref, scope=scope, limit=1)["object"]["metadata"]

    def annotate(self, page, *, scope, request_context=None):
        """Attach only the neutral overview selected by Universe at this page's cut."""
        cache, items = {}, []
        context = identity(request_context)
        for item in page["items"]:
            ref = item.get("neutral_overview_ref")
            if ref is not None:
                ref = _ref(ref)
                cache_key = encoded(ref)
                if cache_key not in cache:
                    cache[cache_key] = self._annotation(item, ref, scope)
                result = cache[cache_key]
                item = {**item, "overview_ref": ref}
                summary, coverage = result.get("summary"), result.get("coverage")
                if isinstance(summary, str) and summary.strip():
                    item["summary"] = summary
                if isinstance(coverage, dict) and coverage:
                    item["overview_coverage"] = coverage
                detail, context_key = result.get("detail"), result.get("context_key")
                if detail in ("overview", "detailed") and isinstance(context_key, str) and context_key.strip():
                    item["overview_applicability"] = {"detail": detail, "context_key": context_key,
                                                       "request_context_match": context_key == context}
                item.update({key: result[key] for key in ("material_ref", "representation_ref") if result.get(key) is not None})
            items.append(item)
        files = self.knowledge._files()
        if files:
            bindings = files.lookup_many((item["overview_ref"] for item in items if item.get("overview_ref")), view="overview")
            items = [{**item, "overview_file": bindings[encoded(item["overview_ref"])]}
                     if item.get("overview_ref") and encoded(item["overview_ref"]) in bindings else item for item in items]
        return {**page, "items": items}
