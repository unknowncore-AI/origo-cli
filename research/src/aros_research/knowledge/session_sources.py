"""Continue exact Session sources across project moves using existing receipts.

This is not a project grant: enumeration keeps its requested scope, and only
versions actually read or produced by this Session can use a saved scope.
"""
from __future__ import annotations

import json
from contextlib import closing
from itertools import islice

from ..database import connect
from ..storage.sql import json_text
from ._storage import encoded, identity, normalize_scope
from .client import UniverseNotFound


def _same_owner(left, right):
    return all(left.get(key) == right.get(key) for key in ("user_id", "workspace_id"))


def _key(scope, session_id, value):
    return identity([{key: scope[key] for key in ("user_id", "workspace_id")}, session_id, value])


def source_scope(knowledge, scope, session_id, ref):
    """Return a proven exact-version source scope for an authenticated Session."""
    row = knowledge.db.execute("SELECT scope_json FROM knowledge_session_sources WHERE key=:key",
                               {"key": _key(scope, session_id, ref)}).fetchone()
    return json.loads(row[0]) if row else None


def _retained(db, keys):
    parameters = {f"key_{index}": key for index, key in enumerate(keys)}
    placeholders = ",".join(":" + key for key in parameters)
    return db.execute(f"""SELECT ref_json,scope_json FROM knowledge_session_sources
        WHERE key IN ({placeholders})""", parameters).fetchall()


def resolve_scopes(db, universe, spec, refs, *, tool_call_id=None):
    """Reuse proven owners; read missing exact versions in the caller's scope."""
    scope, session_id = spec["scope"], spec.get("domain", {}).get("session_id")
    refs = {encoded(ref): ref for ref in refs
            if isinstance(ref, dict) and set(ref) == {"origin", "object_id", "version_id"}
            and all(isinstance(value, str) and value for value in ref.values())}
    owners = {}
    values = list(refs.values())
    if session_id:
        for start in range(0, len(values), 100):
            rows = _retained(db, (_key(scope, session_id, ref) for ref in values[start:start + 100]))
            owners.update((row["ref_json"], json.loads(row["scope_json"])) for row in rows)
    pending = [ref for key, ref in refs.items() if key not in owners]
    source = {"run_id": spec["run_id"]}
    source.update({"tool_call_id": tool_call_id} if tool_call_id else {"kind": "knowledge_contribution"})
    for start in range(0, len(pending), 100):
        batch = pending[start:start + 100]
        try:
            pages = universe.request({"op": "read_batch", "scope": scope, "refs": batch, "limit": 1})["items"]
        except UniverseNotFound:
            # A typed derived source can cite an unavailable original. Keep
            # the successful read and retain only independently visible refs.
            pages = []
            for ref in batch:
                try:
                    pages.append(universe.read(ref, scope=scope, limit=1))
                except UniverseNotFound:
                    continue
        records = [(page["object"]["ref"], page["object"]["scope"]) for page in pages]
        owners.update((encoded(ref), saved) for ref, saved in records)
        if session_id:
            _bind_many(db, scope, session_id, records, source, known_missing=True)
    return owners


def _bind(db, scope, session_id, ref, source_scope, source):
    _bind_many(db, scope, session_id, [(ref, source_scope)], source)


def _bind_many(db, scope, session_id, records, source, *, known_missing=False):
    records = iter(records)
    bound = set()
    provenance = encoded(source)
    while batch := list(islice(records, 100)):
        pending = {}
        for ref, saved in batch:
            if not isinstance(ref, dict) or set(ref) != {"origin", "object_id", "version_id"}:
                continue
            name = encoded(ref)
            if name in bound or not _same_owner(scope, saved):
                continue
            bound.add(name)
            pending[name] = dict(key=_key(scope, session_id, ref), ref=name, scope=encoded(saved), source=provenance)
        if pending and not known_missing:
            for row in _retained(db, (item["key"] for item in pending.values())):
                pending.pop(row["ref_json"], None)
        if not pending:
            continue
        owners = (("knowledge-session-source", item["key"]) for item in pending.values())
        with db.transaction(write=True, owners=owners):
            db.executemany("""INSERT INTO knowledge_session_sources(key,ref_json,scope_json,source_json)
                VALUES(:key,:ref,:scope,:source) ON CONFLICT(key) DO NOTHING""", pending.values())
    return bound


def _matches(dialect, column, path):
    return " AND ".join(f"{json_text(dialect, column, *path, key)}=:{key}"
                        for key in ("origin", "object_id", "version_id"))


def _operation_scopes(knowledge, ref, scope, session_id):
    db = knowledge.db
    session = json_text(db.dialect, "spec_json", "domain", "session_id")
    rows = db.execute(f"""SELECT spec_json FROM knowledge_tasks WHERE {session}=:session
        AND {_matches(db.dialect, 'result_ref_json', ())}""", {**ref, "session": session_id})
    for row in rows:
        saved = json.loads(row[0])["scope"]
        if _same_owner(saved, scope):
            yield saved
    session = json_text(db.dialect, "request_json", "spec", "domain", "session_id")
    # A prepared request alone is not evidence of access. The manifest exists
    # only after both source versions were read and their relationship checked.
    refs = [("result_json", ("overview_ref",)),
            ("manifest_json", ("source", "material_ref")),
            ("manifest_json", ("source", "representation_ref"))]
    selected = " OR ".join(f"({_matches(db.dialect, column, path)})" for column, path in refs)
    original = _matches(db.dialect, "manifest_json", ("source", "material_ref"))
    parsed = _matches(db.dialect, "manifest_json", ("source", "representation_ref"))
    original_scope = json_text(db.dialect, "manifest_json", "source", "scope")
    parsed_scope = json_text(db.dialect, "manifest_json", "source", "representation_scope")
    rows = db.execute(f"""SELECT CASE
        WHEN {original} THEN COALESCE({original_scope},scope_json)
        WHEN {parsed} THEN COALESCE({parsed_scope},scope_json)
        ELSE scope_json END FROM knowledge_overviews
        WHERE {session}=:session AND ({selected})""", {**ref, "session": session_id})
    for row in rows:
        saved = json.loads(row[0])
        if _same_owner(saved, scope):
            yield saved
    rows = db.execute(f"""SELECT o.scope_json FROM knowledge_syntheses o
        WHERE {json_text(db.dialect, 'o.request_json', 'spec', 'domain', 'session_id')}=:session
            AND {_matches(db.dialect, 'o.result_json', ('synthesis_ref',))}
        UNION ALL
        SELECT o.scope_json FROM knowledge_synthesis_stages s JOIN knowledge_syntheses o ON o.key=s.task_key
        WHERE {json_text(db.dialect, 'o.request_json', 'spec', 'domain', 'session_id')}=:session
            AND {_matches(db.dialect, 's.output_ref_json', ())}""", {**ref, "session": session_id})
    for row in rows:
        saved = json.loads(row[0])
        if _same_owner(saved, scope):
            yield saved
    yield from _synthesis_scopes(knowledge, ref, scope, session_id)


def _synthesis_scopes(knowledge, ref, scope, session_id):
    """Follow consumed predecessors through domain manifests, never body refs."""
    db = knowledge.db
    session = json_text(db.dialect, "request_json", "spec", "domain", "session_id")
    # Only the validated manifest, never a prepared request, establishes source
    # access. Each original/parsed/overview version retains its actual scope.
    materials = json_text(db.dialect, "manifest_json", "materials")
    parts = json_text(db.dialect, "manifest_json", "part_refs")
    previous = json_text(db.dialect, "manifest_json", "previous_ref")
    previous_scope = json_text(db.dialect, "manifest_json", "previous_scope")
    projection = f"""SELECT key,scope_json,{materials} AS materials,{parts} AS parts,
        {previous} AS previous_ref,{previous_scope} AS previous_scope FROM knowledge_syntheses"""
    rows = list(db.execute(f"{projection} WHERE {session}=:session AND {materials} IS NOT NULL",
                           {"session": session_id}))
    visited = set()
    while rows:
        row = rows.pop()
        if row["key"] in visited:
            continue
        visited.add(row["key"])
        saved = json.loads(row["scope_json"])
        if not _same_owner(saved, scope):
            continue
        if ref in json.loads(row["parts"] or "[]"):
            yield saved
        if row["parts"] is None and db.execute(f"""SELECT 1 FROM knowledge_synthesis_stages
            WHERE task_key=:task AND {_matches(db.dialect, 'output_ref_json', ())} LIMIT 1""",
            {**ref, "task": row["key"]}).fetchone():
            yield saved
        for item in json.loads(row["materials"]):
            for field, scope_field in (("material_ref", "scope"), ("representation_ref", "representation_scope"),
                                       ("overview_ref", "overview_scope")):
                saved = item.get(scope_field)
                if item.get(field) == ref and saved and _same_owner(saved, scope):
                    yield saved
        predecessor = json.loads(row["previous_ref"] or "null")
        # Older validated manifests did not store the predecessor's scope.
        # The original reader scope remains subject to Universe visibility.
        prior_scope = json.loads(row["previous_scope"] or row["scope_json"])
        if predecessor and _same_owner(prior_scope, scope):
            if ref == predecessor:
                yield prior_scope
            # The consumed root must match an actual published domain receipt.
            # Arbitrary material JSON or mentioned refs confer no descendant access.
            prior = db.execute(f"""{projection} WHERE phase='published' AND scope_json=:scope
                AND {_matches(db.dialect, 'result_json', ('synthesis_ref',))}
                ORDER BY rowid LIMIT 1""", {**predecessor, "scope": encoded(prior_scope)}).fetchone()
            if prior:
                rows.append(prior)


def _records(action, value):
    """Only typed tool output fields, never arbitrary sources/metadata/prose."""
    if not isinstance(value, dict) or value.get("error") or value.get("is_error"):
        return
    if action in {"read", "save", "reference", "annotate"}:
        objects = [value.get("object")]
    elif action == "ingest":
        objects = [value.get("material"), value.get("representation")]
    elif action == "acquire":
        objects = [item.get(name) for item in value.get("items", [])
                   for name in ("material", "representation")]
        objects.extend({"ref": item["collection"]["manifest_ref"], "scope": item["collection"].get("scope")}
                       for item in value.get("items", []) if (item.get("collection") or {}).get("manifest_ref"))
    elif action in {"find", "query", "history"}:
        objects = value.get("items", [])
        if action == "query":
            objects = list(objects)
            for item in value.get("items", []):
                original = item.get("object")
                if isinstance(original, dict) and original.get("ref") != item.get("ref"):
                    objects.append(original)
    elif action == "entries":
        objects = [{"ref": value.get("ref"), "scope": value.get("scope")},
                   *(item for item in value.get("items", []) if item.get("kind") == "file")]
    else:
        objects = []
    for item in objects:
        if isinstance(item, dict) and isinstance(item.get("ref"), dict):
            yield item["ref"], item.get("scope")
    if action in {"investigate", "interpret"} and value.get("result_ref"):
        yield value["result_ref"], None
    if action == "overview" and value.get("overview_ref"):
        yield value["overview_ref"], None
    if action == "synthesize":
        if value.get("synthesis_ref"):
            yield value["synthesis_ref"], value.get("scope")
        if value.get("previous_ref") and value.get("previous_scope"):
            yield value["previous_ref"], value["previous_scope"]
        for item in value.get("materials", []):
            for field, scope_field in (("material_ref", "scope"), ("representation_ref", "representation_scope"),
                                       ("overview_ref", "overview_scope")):
                if item.get(field) and item.get(scope_field):
                    yield item[field], item[scope_field]
    if action == "map":
        for item in value.get("items", []):
            for field in ("material_ref", "representation_ref", "overview_ref"):
                if item.get(field):
                    yield item[field], item.get("scope")


def record_result(state_path, spec, call, value, *, universe=None):
    """Record actual typed outputs before native context can be compacted."""
    session_id = spec.get("domain", {}).get("session_id")
    action = call["arguments"].get("action")
    records = list(_records(action, value)) if session_id else []
    if not records:
        return
    with closing(connect(state_path)) as db:
        bound = _bind_many(db, spec["scope"], session_id,
                           ((ref, owner or spec["scope"]) for ref, owner in records),
                           {"run_id": spec["run_id"], "tool_call_id": call["tool_call_id"]})
        if universe is not None:
            from .task_results import material_references
            refs = list(material_references(action, value))
            if action == "query":
                refs.extend(item["excerpt_location"]["ref"] for item in value["items"]
                            if item.get("excerpt_location", {}).get("ref"))
            resolve_scopes(db, universe, spec, (ref for ref in refs if encoded(ref) not in bound),
                           tool_call_id=call["tool_call_id"])


def _recover_context_maps(knowledge, research, scope, session_id):
    # Automatic Main inputs precede native tool receipts. Read only their
    # saved typed map, not arbitrary prefix text or the old project's catalog.
    step_map = json_text(research.db.dialect, "s.checkpoint", "knowledge_map")
    run_map = json_text(research.db.dialect, "c.checkpoint", "knowledge_map")
    rows = research.db.execute(f"""SELECT s.id AS step_id,NULL AS run_id,{step_map} AS map
        FROM research_steps s WHERE s.session_id=:session AND {step_map} IS NOT NULL
        UNION ALL
        SELECT NULL AS step_id,r.id AS run_id,{run_map} AS map
        FROM research_run_contexts c JOIN research_runs r ON r.id=c.run_id
        WHERE r.session_id=:session AND {run_map} IS NOT NULL""", {"session": session_id})
    for row in rows:
        snapshot = json.loads(row["map"])
        if snapshot.get("schema") != "research-knowledge-context.v1":
            continue
        source = {"kind": "context_knowledge_map",
                  **{key: row[key] for key in ("step_id", "run_id") if row[key] is not None}}
        records = ((ref, saved) for ref, saved in _records("map", snapshot) if saved is not None)
        _bind_many(knowledge.db, scope, session_id, records, source)


def _recover_runs(knowledge, research, scope, session_id):
    project = json_text(research.db.dialect, "control_data", "spec", "scope", "project_id")
    owner = " AND ".join(f"{json_text(research.db.dialect, 'control_data', 'spec', 'scope', key)}=:{key}"
                         for key in ("user_id", "workspace_id"))
    rows = research.store.all(f"""SELECT id,revision FROM research_runs
        WHERE session_id=:session AND snapshot IS NOT NULL AND {owner}
        AND COALESCE({project},'')<>:project""",
        dict(session=session_id, user_id=scope["user_id"], workspace_id=scope["workspace_id"],
             project=scope.get("project_id", "")))
    for row in rows:
        cursor_key = _key(scope, session_id, row["id"])
        cursor = knowledge.db.execute("SELECT revision,acquisitions_json FROM knowledge_session_source_runs WHERE key=:key",
                                      {"key": cursor_key}).fetchone()
        if cursor and cursor["revision"] >= row["revision"]:
            _recover_acquisitions(knowledge, scope, session_id, json.loads(cursor["acquisitions_json"]))
            continue
        native = research.store.require("research_runs", row["id"])
        spec = json.loads(native["spec"])
        saved_scope = spec["scope"]
        snapshot = json.loads(native["snapshot"])
        # Imported context can contain other Runs' observations. Only native
        # calls after this Run's frozen prefix establish source ownership.
        messages = snapshot.get("messages", [])[len(spec.get("messages", [])):]
        calls = {call["tool_call_id"]: call for message in messages
                 if message.get("role") == "assistant" for call in message.get("tool_calls", [])
                 if call.get("name") in {"knowledge", "read_source"}}
        for message in messages:
            call = calls.get(message.get("tool_call_id"))
            if message.get("role") != "tool" or not call:
                continue
            for block in message.get("content", []):
                if block.get("type") != "text":
                    continue
                try:
                    value = json.loads(block["text"])
                except (ValueError, TypeError):
                    continue
                from ..source_tools import receipt_arguments
                arguments = receipt_arguments(call, message, value)
                if arguments is None:
                    continue
                records = _records(arguments.get("action"), value)
                _bind_many(knowledge.db, scope, session_id, ((ref, owner or saved_scope) for ref, owner in records),
                           {"run_id": spec["run_id"], "tool_call_id": call["tool_call_id"]})
        # An old Run's acquisition can finish after its last observation (or
        # cancellation). Resolve that exact native operation, not a project list.
        acquisitions = []
        for call_id, call in calls.items():
            args = call["arguments"]
            if args.get("action") != "acquire":
                continue
            from ..knowledge_access import bind_sources
            from .acquisition import _source
            try:
                sources = bind_sources(args["sources"], spec["workspace_root"], spec.get("working_directory", "."), gateway=knowledge.gateway)
                sources = [_source(source) for source in sources]
            except (KeyError, TypeError, ValueError):
                continue
            acquisitions.append({"key": identity([normalize_scope(saved_scope), f"{spec['run_id']}:{call_id}"]),
                                 "scope": saved_scope, "sources": sources,
                                 "run_id": spec["run_id"], "tool_call_id": call_id})
        with knowledge.db.transaction(write=True, owner=("knowledge-source-run", cursor_key)):
            knowledge.db.execute("""INSERT INTO knowledge_session_source_runs(key,revision,acquisitions_json)
                VALUES(:key,:revision,:acquisitions) ON CONFLICT(key) DO UPDATE SET
                revision=excluded.revision,acquisitions_json=excluded.acquisitions_json
                WHERE knowledge_session_source_runs.revision<excluded.revision""",
                dict(key=cursor_key, revision=native["revision"], acquisitions=encoded(acquisitions)))
        _recover_acquisitions(knowledge, scope, session_id, acquisitions)


def _recover_acquisitions(knowledge, scope, session_id, acquisitions):
    for operation in acquisitions:
        saved = knowledge.db.execute("SELECT request_json FROM knowledge_acquisitions WHERE key=:key",
                                     {"key": operation["key"]}).fetchone()
        if saved is None or json.loads(saved[0])["sources"] != operation["sources"]:
            continue
        items = knowledge.db.execute("SELECT result_json FROM knowledge_acquisition_items WHERE task_key=:key AND result_json IS NOT NULL",
                                     {"key": operation["key"]}).fetchall()
        records = ((ref, saved or operation["scope"]) for item in items
                   for ref, saved in _records("acquire", {"items": [json.loads(item[0])]}))
        _bind_many(knowledge.db, scope, session_id, records, {key: operation[key] for key in ("run_id", "tool_call_id")})


def read_source(knowledge, research, ref, *, scope, session_id, offset=0, limit=65536, pointer=None):
    """The adapter authenticates Session access; Universe still checks each read."""
    try:
        return knowledge.read_source(ref, scope=scope, offset=offset, limit=limit, pointer=pointer)
    except UniverseNotFound as missing:
        scope = normalize_scope(scope)
        if not session_id or set(ref) != {"origin", "object_id", "version_id"}:
            raise
        session = research.store.require("research_sessions", session_id)
        current = json.loads(session["scope"])
        if not _same_owner(current, scope):
            raise missing
        from ..core.run_identity import registered_scope
        if normalize_scope(current) != scope and not registered_scope(research, session_id, scope):
            raise missing
        saved = source_scope(knowledge, scope, session_id, ref)
        if saved:
            return knowledge.read_source(ref, scope=saved, offset=offset, limit=limit, pointer=pointer)
        from ..long_memory.sources import publication_scope
        saved = publication_scope(research, ref, scope=scope, session_id=session_id)
        if saved:
            result = knowledge.read_source(ref, scope=saved, offset=offset, limit=limit, pointer=pointer)
            _bind(knowledge.db, scope, session_id, ref, saved, {"kind": "research_memory_publication"})
            return result
        for operation_scope in _operation_scopes(knowledge, ref, scope, session_id):
            try:
                result = knowledge.read_source(ref, scope=operation_scope, offset=offset, limit=limit, pointer=pointer)
            except UniverseNotFound:
                continue
            _bind(knowledge.db, scope, session_id, ref, result["object"]["scope"], {"kind": "knowledge_operation"})
            return result
        from .human_sources import recover as recover_human_sources
        for recover in (recover_human_sources, _recover_context_maps, _recover_runs):
            recover(knowledge, research, scope, session_id)
            saved = source_scope(knowledge, scope, session_id, ref)
            if saved:
                return knowledge.read_source(ref, scope=saved, offset=offset, limit=limit, pointer=pointer)
        raise missing
