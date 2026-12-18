"""Frozen library selections and reading views for user Knowledge map tasks.

prepare_task checks command replay before calling prepare_request and persists
its first bounded source cut even when no model is configured. The user-task
worker persists each advance_selection result before advancing another page,
then passes materials/question to the existing synthesis owner. Browsing uses only saved
tasks and synthesis observations; it never repeats the library query.
"""
from copy import deepcopy

from ..database import local_path
from ._storage import encoded, identity, normalize_scope, operation_lock
from .client import UniverseConflict
from .overview import _ref
from .overview_identity import fields as identity_fields


def _optional_text(value, name):
    if value is not None and (not isinstance(value, str) or not value.strip()):
        raise ValueError(f"{name} must be a nonempty string when supplied")
    return value


def _pair(item):
    if (not isinstance(item, dict)
            or set(item) - {"material_ref", "representation_ref", "overview_ref"}
            or not {"material_ref", "representation_ref"}.issubset(item)):
        raise ValueError("Each material needs exact material_ref and representation_ref")
    return {name: _ref(ref) for name, ref in item.items()}


def _key(item):
    return encoded([item["material_ref"], item["representation_ref"]])


def normalize_selection(*, topic=None, question=None, query="", category=None, materials=None):
    """Normalize the caller's intent without reading a mutable catalog or ref."""
    topic = _optional_text(topic, "topic")
    question = _optional_text(question, "question")
    category = _optional_text(category, "category")
    if not isinstance(query, str):
        raise ValueError("query must be text")
    if materials is not None and (query.strip() or category is not None):
        raise ValueError("materials cannot be combined with query or category")
    if materials is not None:
        if not isinstance(materials, list) or not materials:
            raise ValueError("materials must be a nonempty list of exact source pairs")
        materials = [_pair(item) for item in materials]
        if len({_key(item) for item in materials}) != len(materials):
            raise ValueError("Select each material/representation version pair once")
    return {"topic": topic, "question": question, "query": query, "category": category, "materials": materials}


def prepare_task(knowledge, *, scope, operation_id, topic=None, question=None, query="", category=None, materials=None):
    """Create/replay a map through UserKnowledgeTasks without reselecting refs.

    The existing operation lock serializes initial selection across requests;
    no database transaction spans catalog I/O. Configuration, waiting, and
    synthesis execution remain with the user-task owner.
    """
    scope = normalize_scope(scope)
    if not isinstance(operation_id, str) or not operation_id.strip():
        raise ValueError("operation_id must be nonempty text")
    incoming = normalize_selection(topic=topic, question=question, query=query, category=category, materials=materials)
    tasks = knowledge.user_tasks()
    key = identity([scope, operation_id])
    path = local_path(knowledge.state_path).parent / "knowledge-user-tasks" / (key + ".selection.lock")
    with operation_lock(knowledge.state_path, path, "knowledge-map-selection", key) as check:
        try:
            saved = tasks.get(operation_id, scope=scope)
        except KeyError:
            saved = None
        if saved is not None:
            original = saved["request"].get("selection", {}).get("input")
            if saved["kind"] != "map" or normalize_scope(saved["scope"]) != scope or original != incoming:
                raise UniverseConflict("conflict", "Map operation already has different selection inputs")
            return saved
        request = prepare_request(knowledge, scope=scope, **incoming)
        check()
        return tasks.prepare(scope=scope, operation_id=operation_id, kind="map", request=request)


def _explicit(knowledge, selected, scope):
    from .synthesis_sources import validate_source
    metadata = []
    for item in selected:
        raw = knowledge.universe.read(item["material_ref"], scope=scope, limit=1)["object"]
        parsed = (raw if item["representation_ref"] == raw["ref"] else
                  knowledge.universe.read(item["representation_ref"], scope=scope, limit=1)["object"])
        direct = validate_source(raw, parsed)
        if item.get("overview_ref"):
            # Access is checked now; synthesis verifies the interpretation's
            # exact source binding before admitting any model work.
            knowledge.universe.read(item["overview_ref"], scope=scope, limit=1)
        metadata.append({"title": raw["title"], "kind": raw["kind"], "scope": raw["scope"],
                         "representation_scope": parsed["scope"],
                         "parsing": ({"status": "not_reported", "basis": "authored_text"} if direct else
                                     deepcopy(parsed.get("metadata", {}).get("parsing")))})
    return metadata


def prepare_request(knowledge, *, scope, topic=None, question=None, query="", category=None, materials=None):
    """Fix the selection input and first metadata-only page, not the whole scan.

    topic names the user's research subject; only query/category filter the
    catalog. An empty query without materials selects readable versions of the
    retained library, not every file on disk. Category
    filtering belongs to knowledge.query, never to this projection.
    """
    scope = normalize_scope(scope)
    original = normalize_selection(topic=topic, question=question, query=query, category=category, materials=materials)
    selected = deepcopy(original["materials"]) if materials is not None else []
    selection = {
        "schema": "research-knowledge-map-selection.v2", "scope": scope,
        "mode": "materials" if materials is not None else "query" if query.strip() or category else "library",
        "phase": "collecting", "selected_count": len(selected), "input": original, "sources": [],
        "cursor": 0 if materials is not None else None,
        "source_cut": {"basis": "exact_material_representation_versions", "fingerprint": identity([scope, selected])}
                      if materials is not None else None,
    }
    if materials is None:
        selection.update(query_syntax="literal", query_pages=0, matched_parts=0)
    if question is None:
        subject = f"the user-named research topic {topic!r}" if topic else "the selected Knowledge library"
        question = (f"Build a research map of {subject} from the selected source texts: identify subjects, "
                    "methods, findings, connections, disagreements and open questions with source evidence. "
                    "Distinguish source claims from established results and unread or partial sources. "
                    "Assess relevance from the contents, not directory names or selection labels; "
                    "identify unrelated sources without inventing connections.")
    request = {"topic": topic, "query": query, "category": category, "selection": selection,
               "materials": selected, "question": question}
    # Explicit refs are already frozen. Authorization/source-link validation
    # moves to bounded worker batches as well, before any model admission.
    return request if materials is not None else _query_page(knowledge, request, scope, limit=1)


def _finish_selection(request):
    selection = request["selection"]
    selection["selected_count"] = len(request["materials"])
    if selection["cursor"] is None and not selection.get("pending_sources"):
        if not request["materials"]:
            raise ValueError("No acquired text sources match this map selection")
        selection["phase"] = "ready"
        selection["materials_fingerprint"] = identity([selection["scope"], request["materials"]])
    return request


def _add_source(request, pair, source, seen, *, representation_scope=None):
    key = _key(pair)
    if key in seen:
        return False
    seen.add(key)
    request["materials"].append(pair)
    direct = pair["material_ref"] == pair["representation_ref"]
    request["selection"]["sources"].append({
        "title": source["title"], **({"kind": source["kind"]} if "kind" in source else {}),
        "scope": deepcopy(source["scope"]),
        "representation_scope": deepcopy(representation_scope or source["scope"]),
        "parsing": ({"status": "not_reported", "basis": "authored_text"} if direct else
                    deepcopy(source.get("metadata", {}).get("parsing")))})
    return True


def _catalog_sources(request, page):
    selection = request["selection"]
    seen = {_key(item) for item in request["materials"]}
    for item in page["items"]:
        metadata = item.get("metadata", {})
        if metadata.get("material_ref") and metadata.get("representation_ref"):
            pair = _pair({name: metadata[name] for name in ("material_ref", "representation_ref")})
            source = {**(item.get("object") or item), "metadata": metadata}
            _add_source(request, pair, source, seen, representation_scope=item["scope"])
            continue
        source = item.get("object") or item
        if source["kind"] in {"note", "topic"} and source["media_type"].startswith("text/"):
            reference = _ref(source["ref"])
            _add_source(request, {"material_ref": reference, "representation_ref": reference}, source, seen)
            continue
        if selection["source_cut"].get("through") is None:
            raise ValueError("Knowledge catalog did not return the source cut needed to select parsed versions")
        pending = selection.setdefault("pending_sources", [])
        if not any(source["ref"] == entry["ref"] for entry in pending):
            pending.append({**{name: deepcopy(source[name]) for name in ("ref", "title", "kind", "scope")},
                            "cursor": None, "selected": 0})


def _derived_page(knowledge, request, scope):
    selection = request["selection"]
    pending = selection["pending_sources"][0]
    through = selection["source_cut"]["through"]
    cursor = pending["cursor"]
    page = knowledge.universe.related(pending["ref"], scope=scope, direction="in", predicate="derived_from",
                                      cursor=cursor, through=through, limit=100)
    next_cursor = page["next_cursor"]
    if next_cursor is not None and next_cursor == cursor:
        raise ValueError("Knowledge source cursor did not advance")
    references = [item["subject"] for item in page["items"]]
    records = (knowledge.universe.select(references, scope=scope, through=through, kind="representation")["items"]
               if references else [])
    seen = {_key(item) for item in request["materials"]}
    for record in records:
        if (not record["media_type"].startswith("text/") or
                pending["ref"] not in [source.get("ref") for source in record.get("sources", [])]):
            continue
        pair = {"material_ref": pending["ref"], "representation_ref": record["ref"]}
        source = {**pending, "metadata": record.get("metadata", {})}
        _add_source(request, pair, source, seen, representation_scope=record["scope"])
        pending["selected"] += 1
    if next_cursor is None:
        if not pending["selected"]:
            unread = selection.setdefault("unread_sources", [])
            unread.append({**{name: pending[name] for name in ("ref", "title", "kind", "scope")},
                           "reason": "no_text_representation"})
            selection["unread_source_count"] = len(unread)
        selection["pending_sources"].pop(0)
    else:
        pending["cursor"] = next_cursor
    return _finish_selection(request)


def _query_page(knowledge, request, scope, *, limit):
    selection = request["selection"]
    cursor = selection["cursor"]
    options = {"category": request["category"]} if request["category"] is not None else {}
    page = knowledge.query(request["query"], scope=scope, cursor=cursor, limit=limit,
                           syntax="literal", include_history=False, include_content=False, **options)
    next_cursor = page["next_cursor"]
    if next_cursor is not None and next_cursor == cursor:
        raise ValueError("Knowledge query cursor did not advance")
    if selection["query_pages"] == 0:
        # The public cursor owns the snapshot high-water and as-of material
        # heads. Never decode it or replace it with a query against live heads.
        selection["source_cut"] = {"basis": "catalog_query_snapshot",
            "first_page_next_cursor": deepcopy(next_cursor),
            "fingerprint": identity([scope, selection["input"], next_cursor, page.get("source_cut")])}
        selection["query_coverage"] = deepcopy(page.get("coverage"))
        selection["index_coverage"] = deepcopy(page.get("index_coverage"))
    if page.get("source_cut") is not None:
        selection["source_cut"]["through"] = page["source_cut"]
    _catalog_sources(request, page)
    selection["query_pages"] += 1
    selection["matched_parts"] += len(page["items"])
    selection["cursor"] = deepcopy(next_cursor)
    return _finish_selection(request)


def advance_selection(knowledge, request, *, scope):
    """Advance at most one metadata page; return a value for atomic persistence.

    The caller's existing task lock covers this call and saving the returned
    request (refs and cursor together). A failed query leaves its input intact.
    Model configuration is irrelevant until selection.phase is ready.
    Completed v1 requests remain complete and are never reselected.
    """
    scope = normalize_scope(scope)
    if normalize_scope(request["selection"]["scope"]) != scope:
        raise ValueError("Map selection belongs to a different scope")
    result = deepcopy(request)
    selection = result["selection"]
    if selection.get("phase", "ready") == "ready":
        return result
    if selection.get("pending_sources"):
        return _derived_page(knowledge, result, scope)
    if selection["mode"] != "materials":
        return _query_page(knowledge, result, scope, limit=100)
    offset = selection["cursor"]
    selected = result["materials"][offset:offset + 100]
    selection["sources"].extend(_explicit(knowledge, selected, scope))
    selection["cursor"] = offset + len(selected) if offset + len(selected) < len(result["materials"]) else None
    return _finish_selection(result)


def _reading(source):
    coverage = source.get("coverage") or {}
    if coverage.get("basis") == "selected_parsed_text":
        if coverage.get("reading_complete") is True:
            return "complete"
        if coverage.get("represented_chars", 0) > 0:
            return "partial"
    elif source.get("overview_ref") and coverage:
        return "interpretation_only"
    return "unprocessed"


def project(task, *, synthesis=None, offset=0, limit=20):
    """Page a saved map task, optionally with its owner's current synthesis get.

    No I/O or model execution. Pagination retains the frozen source order.
    Coverage joins exact material AND representation versions, not object IDs,
    titles, or a topic label. Published synthesis and original-text reading are
    separate facts, including for legacy interpretation-only results.
    """
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 100:
        raise ValueError("offset must be nonnegative and limit must be 1..100")
    if task["kind"] != "map":
        raise ValueError("A saved Knowledge map task is required")
    request = task["request"]
    scope = normalize_scope(task["scope"])
    if normalize_scope(request["selection"]["scope"]) != scope:
        raise ValueError("Map selection belongs to a different scope")
    result = (task.get("result") or {}) if synthesis is None else synthesis
    if result.get("scope") is not None and normalize_scope(result["scope"]) != scope:
        raise ValueError("Synthesis belongs to a different scope")
    sources = {_key(item): item for item in result.get("materials", [])}
    states = {name: 0 for name in ("complete", "partial", "unprocessed", "interpretation_only")}
    selected, items = request["materials"], []
    metadata = request["selection"].get("sources", [])
    for index, pair in enumerate(selected):
        source = sources.get(_key(pair), {})
        reading = _reading(source)
        states[reading] += 1
        if not offset <= index < offset + limit:
            continue
        info = metadata[index] if index < len(metadata) else {}
        items.append({**deepcopy(info), **deepcopy(pair), "index": index,
                      **identity_fields(source),
                      **{name: deepcopy(source[name]) for name in ("overview_ref", "overview_scope") if source.get(name)},
                      "read_status": reading, "source_status": source.get("status"),
                      "coverage": deepcopy(source.get("coverage")),
                      "errors": deepcopy(source.get("errors", [])),
                      "read": {"action": "read", "ref": deepcopy(pair["representation_ref"]),
                               "scope": deepcopy(info.get("representation_scope", scope))}})
    coverage = result.get("coverage") or {}
    published = result.get("synthesis_ref") is not None
    return {
        "schema": "research-library-map.v1", "operation_id": task["operation_id"], "scope": scope,
        "kind": "map", "status": task["status"], "waiting_reason": task.get("waiting_reason"),
        "topic": request["topic"], "query": request["query"], "category": request.get("category"),
        "question": request["question"],
        "selection": deepcopy({key: value for key, value in request["selection"].items() if key not in {"sources", "input"}}),
        "coverage": {"selected_materials": len(selected), **states,
                     "basis": "completed_synthesis_source_reading",
                     "synthesis_complete": coverage.get("synthesis_complete", False)},
        "publication": {"status": "published" if published else "unpublished",
                        "synthesis_ref": deepcopy(result.get("synthesis_ref")),
                        "summary": result.get("summary") if published else None,
                        "coverage": deepcopy({key: value for key, value in coverage.items() if key != "materials"})},
        "errors": deepcopy(result.get("errors", [])), "error": deepcopy(task.get("error")),
        "items": items, "next_offset": offset + limit if offset + limit < len(selected) else None,
    }
