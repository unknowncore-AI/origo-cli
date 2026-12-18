"""Durable requested-material coverage; strategy remains in the ordinary Harness Run."""
from __future__ import annotations

from copy import deepcopy
import json

from ..storage.sql import json_text
from ._storage import encoded, identity, normalize_scope, scope_filter
from .client import UniverseConflict
from .coverage_access import ASSESSMENT, MATERIAL, QUOTE, REF, RELATION, RELATION_EVIDENCE, REQUIREMENT
from .coverage_evidence import Evidence
from .material_identity import identifier, url_identity


def _object(value, schema):
    if (not isinstance(value, dict) or set(value) - schema["properties"].keys()
            or set(schema.get("required", [])) - value.keys()):
        raise ValueError("Expected fields " + ", ".join(schema.get("required", [])) + "; allowed " + ", ".join(schema["properties"]))
    return deepcopy(value)


def _text(value):
    if not isinstance(value, str) or not value.strip():
        raise ValueError("Expected nonempty text")
    return value


def _ref(value):
    return {key: _text(text) for key, text in _object(value, REF).items()}


def _quote(value):
    value = _object(value, QUOTE)
    if type(value["offset"]) is not int or value["offset"] < 0:
        raise ValueError("Quote offset must be a nonnegative UTF-8 byte offset")
    _text(value["text"])
    return value


def _requirements(values):
    if not isinstance(values, list) or not values:
        raise ValueError("requirements must be a nonempty list")
    result = []
    for item in values:
        item = _object(item, REQUIREMENT)
        _text(item["id"])
        _text(item["description"])
        item.setdefault("content", "text")
        if item["content"] not in REQUIREMENT["properties"]["content"]["enum"]:
            raise ValueError("Unknown content requirement")
        item["identifiers"] = [identifier(value) for value in item.get("identifiers", [])]
        if "material_ref" in item:
            item["material_ref"] = _ref(item["material_ref"])
        if "title" in item:
            _text(item["title"])
        item["source_urls"] = [url_identity(value) for value in item.get("source_urls", [])]
        item["source_domains"] = [_text(value).strip().lower() for value in item.get("source_domains", [])]
        item["relations"] = [_object(value, RELATION) for value in item.get("relations", [])]
        for relation in item["relations"]:
            _text(relation["predicate"])
            _text(relation["target_requirement_id"])
        result.append(item)
    ids = {item["id"] for item in result}
    if len(ids) != len(result):
        raise ValueError("Requirement ids must be unique")
    if any(link["target_requirement_id"] not in ids for item in result for link in item["relations"]):
        raise ValueError("Relationship target must be a saved requirement")
    return result


def _assessments(values, requirements):
    if not isinstance(values, list):
        raise ValueError("assessments must be a list")
    ids = {item["id"] for item in requirements}
    result = {}
    for item in values:
        item = _object(item, ASSESSMENT)
        ident = item["requirement_id"]
        if ident not in ids or ident in result:
            raise ValueError("Assessment must name one unique saved requirement")
        if item["status"] not in ASSESSMENT["properties"]["status"]["enum"]:
            raise ValueError("Unknown assessment status")
        _text(item["reason"])
        materials = []
        for value in item.get("materials", []):
            value = _object(value, MATERIAL)
            value["material_ref"] = _ref(value["material_ref"])
            if "representation_ref" in value:
                value["representation_ref"] = _ref(value["representation_ref"])
            value["quotes"] = [_quote(quote) for quote in value.get("quotes", [])]
            value.setdefault("content_scope", "unknown")
            if value["content_scope"] not in MATERIAL["properties"]["content_scope"]["enum"]:
                raise ValueError("Unknown source content scope")
            materials.append(value)
        item["materials"] = materials
        relations = []
        for relation in item.get("relations", []):
            relation = _object(relation, RELATION_EVIDENCE)
            _text(relation["predicate"])
            if relation["target_requirement_id"] not in ids:
                raise ValueError("Unknown relationship target requirement")
            for key in ("source_material_ref", "representation_ref", "target_material_ref"):
                relation[key] = _ref(relation[key])
            if ("quote" in relation) == ("link_index" in relation):
                raise ValueError("Relation needs exactly one source quote or source link_index")
            if "quote" in relation:
                relation["quote"] = _quote(relation["quote"])
            elif type(relation["link_index"]) is not int or relation["link_index"] < 0:
                raise ValueError("link_index must be a nonnegative source link index")
            relations.append(relation)
        item["relations"] = relations
        result[ident] = item
    return result


class CoverageService:
    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db

    def _row(self, key):
        row = self.db.execute("SELECT * FROM knowledge_coverages WHERE key=:key", {"key": key}).fetchone()
        if row is None:
            raise KeyError("Unknown coverage request")
        return row

    def prepare(self, question, *, scope, operation_id, requirements=None, task_id=None):
        scope = normalize_scope(scope)
        _text(question)
        _text(operation_id)
        if task_id is not None:
            _text(task_id)
        requirements = _requirements(requirements if requirements is not None else [{"id": "request", "description": question}])
        request = {"question": question, "requirements": requirements, "task_id": task_id}
        key = identity([scope, operation_id])
        record = {"operation_id": operation_id, "scope": scope, "task_id": task_id, "question": question,
                  "revision": 0, "semantics": "material_evidence_not_research_completion",
                  "requirements": requirements, **Evidence(self.knowledge.universe, scope).evaluate(requirements, {})}
        owners = (("knowledge-coverage-task", identity([scope, task_id])),) if task_id else ()
        with self.db.transaction(write=True, owner=("knowledge-coverage", key), owners=owners):
            row = self.db.execute("SELECT request_json FROM knowledge_coverages WHERE key=:key", {"key": key}).fetchone()
            if row and row[0] != encoded(request):
                raise UniverseConflict("conflict", "Coverage identity already has a different question or requirements")
            if task_id:
                existing = self.db.execute("SELECT key FROM knowledge_coverages WHERE scope_json=:scope AND task_id=:task",
                    {"scope": encoded(scope), "task": task_id}).fetchone()
                if existing and existing[0] != key:
                    raise UniverseConflict("conflict", "Knowledge task already owns a coverage request")
            self.db.execute("""INSERT INTO knowledge_coverages(key,scope_json,operation_id,task_id,request_json,record_json)
                VALUES(:key,:scope,:operation,:task,:request,:record) ON CONFLICT(key) DO NOTHING""",
                dict(key=key, scope=encoded(scope), operation=operation_id, task=task_id, request=encoded(request), record=encoded(record)))
        return self.get(operation_id, scope=scope)

    def get(self, operation_id, *, scope):
        scope = normalize_scope(scope)
        key = identity([scope, operation_id])
        record = json.loads(self._row(key)["record_json"])
        rows = self.db.execute(f"""SELECT g.*,
            COALESCE({json_text(self.db.dialect, 's.result_json', 'status')},'pending') AS status
            FROM knowledge_gap_searches g JOIN knowledge_searches s ON s.key=g.search_key
            WHERE g.coverage_key=:key ORDER BY g.coverage_revision,g.operation_id""", {"key": key}).fetchall()
        record["searches"] = [{"operation_id": row["operation_id"],
            "requirement_ids": json.loads(row["request_json"])["requirement_ids"],
            "query": json.loads(row["request_json"])["search"]["query"],
            "coverage_revision": row["coverage_revision"], "status": row["status"],
            "gaps": json.loads(row["gaps_json"])} for row in rows]
        return record

    def for_task(self, task_id, *, scope):
        scope = normalize_scope(scope)
        row = self.db.execute("SELECT operation_id FROM knowledge_coverages WHERE scope_json=:scope AND task_id=:task",
                              {"scope": encoded(scope), "task": task_id}).fetchone()
        return self.get(row[0], scope=scope) if row else None

    def list(self, *, scope, before=None, limit=50, exact_scope=False):
        if not 1 <= limit <= 200 or (before is not None and before < 1):
            raise ValueError("limit must be 1..200 and before a positive cursor")
        where, params = scope_filter(self.db.dialect, "scope_json", normalize_scope(scope))
        if exact_scope:
            where, params = "scope_json=:scope", {"scope": encoded(normalize_scope(scope))}
        if before is not None:
            where += " AND rowid<:before"
            params["before"] = before
        rows = self.db.execute(f"""SELECT rowid AS cursor,operation_id,scope_json,task_id,revision,
            {json_text(self.db.dialect, 'record_json', 'question')} AS question,
            {json_text(self.db.dialect, 'record_json', 'status')} AS status
            FROM knowledge_coverages WHERE {where} ORDER BY rowid DESC LIMIT :limit""",
            {**params, "limit": limit + 1}).fetchall()
        items = [{"cursor": row["cursor"], "operation_id": row["operation_id"], "scope": json.loads(row["scope_json"]),
                  "task_id": row["task_id"], "question": row["question"], "revision": row["revision"], "status": row["status"]}
                 for row in rows[:limit]]
        return {"items": items, "next_before": items[-1]["cursor"] if len(rows) > limit else None}

    def _replay(self, key, command_id, request):
        row = self.db.execute("SELECT request_json,result_json FROM knowledge_coverage_commands WHERE coverage_key=:key AND command_id=:command",
                              {"key": key, "command": command_id}).fetchone()
        if row:
            if row[0] != encoded(request):
                raise UniverseConflict("conflict", "Coverage command already has a different payload")
            return json.loads(row[1])
        return None

    def revise(self, operation_id, *, scope, expected_revision, command_id, requirements=None, assessments=None):
        scope = normalize_scope(scope)
        key = identity([scope, operation_id])
        _text(command_id)
        if type(expected_revision) is not int or expected_revision < 0 or (requirements is None and assessments is None):
            raise ValueError("Revision needs expected_revision and requirements or assessments")
        request = {"expected_revision": expected_revision, "requirements": requirements, "assessments": assessments}
        replay = self._replay(key, command_id, request)
        if replay is not None:
            return replay
        row = self._row(key)
        if row["revision"] != expected_revision:
            raise UniverseConflict("conflict", "Coverage revision changed")
        previous = json.loads(row["record_json"])
        needs = _requirements(requirements) if requirements is not None else previous["requirements"]
        ids = {item["id"] for item in needs}
        claims = {item["requirement_id"]: {key: value for key, value in item.items() if key != "verification"}
                  for item in previous["assessments"] if item["requirement_id"] in ids}
        if assessments is not None:
            claims.update(_assessments(assessments, needs))
        # Immutable source I/O happens outside SQL transactions and owner locks.
        evaluated = Evidence(self.knowledge.universe, scope).evaluate(needs, claims)
        result = {**previous, "revision": expected_revision + 1, "requirements": needs, **evaluated}
        with self.db.transaction(write=True, owner=("knowledge-coverage", key)):
            replay = self._replay(key, command_id, request)
            if replay is not None:
                return replay
            if self._row(key)["revision"] != expected_revision:
                raise UniverseConflict("conflict", "Coverage revision changed during source verification")
            self.db.execute("UPDATE knowledge_coverages SET record_json=:record,revision=:revision WHERE key=:key",
                            dict(record=encoded(result), revision=result["revision"], key=key))
            receipt = self.get(operation_id, scope=scope)
            self.db.execute("""INSERT INTO knowledge_coverage_commands(coverage_key,command_id,request_json,result_json)
                VALUES(:key,:command,:request,:result)""",
                dict(key=key, command=command_id, request=encoded(request), result=encoded(receipt)))
        # The revision receipt is stable even if a search subsequently progresses.
        return receipt

    def prepare_search(self, operation_id, requirement_ids, query, *, scope, search_operation_id, providers=None, limit=5):
        scope = normalize_scope(scope)
        _text(search_operation_id)
        if not isinstance(requirement_ids, list) or not requirement_ids or len(set(requirement_ids)) != len(requirement_ids):
            raise ValueError("Select unique unresolved requirement_ids")
        searcher = self.knowledge._searcher()
        key, search_key = identity([scope, operation_id]), identity([scope, search_operation_id])
        with self.db.transaction(write=True, owner=("knowledge-coverage", key), owners=(("knowledge-search", search_key),)):
            record = json.loads(self._row(key)["record_json"])
            previous = self.db.execute("SELECT * FROM knowledge_gap_searches WHERE search_key=:key", {"key": search_key}).fetchone()
            if previous:
                saved = json.loads(previous["request_json"])
                if (previous["coverage_key"] != key or saved["requirement_ids"] != requirement_ids or
                        not searcher._matches_request(saved["search"], query, providers, limit)):
                    raise UniverseConflict("conflict", "Gap search already has a different request")
            else:
                search = searcher._request(query, providers, limit)
                request = {"requirement_ids": requirement_ids, "search": search}
                gaps = [gap for gap in record["unresolved_gaps"] if gap["requirement_id"] in requirement_ids]
                if {gap["requirement_id"] for gap in gaps} != set(requirement_ids):
                    raise ValueError("Gap search requires saved unresolved requirements with concrete reasons")
                searcher._save_request(self.db, search_key, scope, search_operation_id, search)
                self.db.execute("""INSERT INTO knowledge_gap_searches(search_key,coverage_key,operation_id,request_json,gaps_json,coverage_revision)
                    VALUES(:search,:coverage,:operation,:request,:gaps,:revision)""",
                    dict(search=search_key, coverage=key, operation=search_operation_id, request=encoded(request),
                         gaps=encoded(gaps), revision=record["revision"]))
        return searcher.get(search_operation_id, scope=scope)
