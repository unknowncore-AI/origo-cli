"""Rank exact source candidates from lexical, semantic and relation retrieval.

The saved selection contains references and locations, never source bodies.
Its short cursor makes subsequent pages stable without repeating inference.
"""
import base64
from copy import deepcopy
import json
from time import time
from uuid import uuid4

from ._storage import encoded
from .client import UniverseError

MAX_CANDIDATES = 300
PAGE_LIFETIME = 24 * 60 * 60
RELATED = {"cites", "references", "uses", "depends_on", "derived_from", "supports", "contradicts", "mentions", "related_to"}


def _selection(universe):
    """Reuse exact selection decisions only within this page request."""
    cache = {}

    def select(refs, *, scope, through=None, include_history=False, kind=None, category=None,
               library_filter=None):
        options = dict(scope=scope, through=through, include_history=include_history,
                       kind=kind, category=category, library_filter=library_filter)
        if through is None:
            return universe.select(refs, **options)
        selected = cache.setdefault(encoded(options), {})
        references = [(encoded(ref), ref) for ref in refs]
        missing = {key: ref for key, ref in references if key not in selected}
        if missing:
            page = universe.select(list(missing.values()), **options)
            selected.update((key, None) for key in missing)
            selected.update((encoded(item["ref"]), item) for item in page["items"])
        return {"items": [selected[key] for key, _ in references if selected[key] is not None],
                "source_cut": through}

    return select


def _records(knowledge, refs, scope, cut, *, select=None, **options):
    unique = {encoded(ref): ref for ref in refs}
    items = list(unique.values())
    result = {}
    for start in range(0, len(items), 100):
        page = (select or knowledge.universe.select)(items[start:start + 100], scope=scope, through=cut, **options)
        result.update((encoded(item["ref"]), item) for item in page["items"])
    return result


def _request(scope, exact, query, syntax, mode, kind, category, include_history, library_filter=None):
    return {"scope": scope, "exact_scope": exact, "query": query, "syntax": syntax,
            "mode": mode, "kind": kind, "category": category, "include_history": include_history,
            **({"library_filter": library_filter} if library_filter is not None else {})}


def prepare(knowledge, semantic, query, search, *, scope, syntax, mode, kind, category, include_history, retrieval,
            library_filter=None, select=None):
    filters = {"library_filter": library_filter} if library_filter is not None else {}
    from .discovery import natural_terms
    terms = natural_terms(query) if mode == "auto" and syntax == "literal" else None
    lexical = knowledge.universe.discover(search, scope=scope, kind=kind, category=category,
                                          include_history=include_history, limit=100,
                                          terms=terms, **filters)
    cut = lexical["source_cut"]
    candidates = {}

    def add(reference, original, signal, rank, fragment=None, weight=1.0, location=None):
        key = encoded(original)
        current = candidates.setdefault(key, {"ref": reference, "object_ref": original,
            "signals": [], "score": 0.0, "fragment": fragment})
        if signal not in current["signals"]:
            current["signals"].append(signal)
            current["score"] += weight / (60 + rank)
            if fragment is not None and current["fragment"] is None:
                current["ref"], current["fragment"] = reference, fragment
            if location is not None:
                current["excerpt_location"] = location

    if mode != "semantic":
        for rank, item in enumerate(lexical["items"], 1):
            add(item["ref"], item["object"]["ref"], "keyword", rank, location=item.get("excerpt_location"))
    matches = semantic.search(query, scope, count=MAX_CANDIDATES, include_history=include_history,
                              kind=kind, category=category, through=cut, select=select, **filters)
    selected = _records(knowledge, (hit["ref"] for hit in matches), scope, cut,
                        include_history=include_history, library_filter={"state": "all"}, select=select)
    originals = _records(knowledge, (hit["object_ref"] for hit in matches), scope, cut,
                         include_history=include_history, kind=kind, category=category, select=select, **filters)
    seen = set()
    for hit in matches:
        key = encoded(hit["object_ref"])
        if encoded(hit["ref"]) not in selected or key not in originals or key in seen:
            continue
        seen.add(key)
        add(hit["ref"], hit["object_ref"], "semantic", len(seen), hit)
    if mode != "semantic":
        # A relation is supporting retrieval context, not scientific authority.
        # Bound expansion from the highest ranked direct matches.
        neighbors = []
        seeds = sorted(candidates.values(), key=lambda item: -item["score"])[:8]
        pages = knowledge.universe.related_many([item["object_ref"] for item in seeds],
            scope=scope, direction="both", limit=8, through=cut)["items"] if seeds else []
        for seed, relations in zip(seeds, pages):
            for relation in relations["items"]:
                if relation["predicate"] not in RELATED:
                    continue
                other = relation["target"] if relation["subject"] == seed["object_ref"] else relation["subject"]
                if other != seed["object_ref"]:
                    neighbors.append(other)
        adjacent = _records(knowledge, neighbors, scope, cut, kind=kind, category=category or "all", select=select, **filters)
        for rank, item in enumerate(adjacent.values(), 1):
            add(item["ref"], item["ref"], "relation", rank, weight=0.15)
    items = sorted(candidates.values(), key=lambda item: (-item["score"], encoded(item["object_ref"])))[:MAX_CANDIDATES]
    for item in items:
        item.pop("score")
    selection = {"items": items, "source_cut": cut, "retrieval": retrieval}
    ident, timestamp = uuid4().hex, int(time())
    request = _request(scope, knowledge.exact_scope, query, syntax, mode, kind, category, include_history, library_filter)
    with knowledge.db.transaction(write=True, owner=("knowledge-discovery", ident)):
        knowledge.db.execute("DELETE FROM knowledge_discovery_pages WHERE created_at<:before", {"before": timestamp - PAGE_LIFETIME})
        knowledge.db.execute("""INSERT INTO knowledge_discovery_pages(key,scope_json,request_json,selection_json,created_at)
            VALUES(:key,:scope,:request,:selection,:now)""",
            {"key": ident, "scope": encoded(scope), "request": encoded(request), "selection": encoded(selection), "now": timestamp})
    return ident, selection


def page(knowledge, semantic, query, search, *, scope, syntax, mode, kind, category,
         include_history, cursor, limit, retrieval, library_filter=None):
    if type(limit) is not int or not 1 <= limit <= 100:
        raise ValueError("Search page size must be 1..100")
    select = _selection(knowledge.universe)
    offset = 0
    if cursor:
        try:
            prefix, ident, value = cursor.split(":")
            offset = int(value)
            if prefix != "kd" or offset < 0:
                raise ValueError
        except (TypeError, ValueError):
            raise ValueError("Invalid semantic search cursor") from None
        row = knowledge.db.execute("SELECT * FROM knowledge_discovery_pages WHERE key=:key", {"key": ident}).fetchone()
        if row is None or row["created_at"] < time() - PAGE_LIFETIME:
            raise UniverseError("search_expired", "This search page expired; run the query again")
        request = _request(scope, knowledge.exact_scope, query, syntax, mode, kind, category, include_history, library_filter)
        if row["request_json"] != encoded(request):
            raise ValueError("Search cursor belongs to a different query or research scope")
        selected = json.loads(row["selection_json"])
    else:
        ident, selected = prepare(knowledge, semantic, query, search, scope=scope, syntax=syntax, mode=mode,
            kind=kind, category=category, include_history=include_history, retrieval=retrieval,
            library_filter=library_filter, select=select)
    rows = selected["items"][offset:offset + limit]
    objects = _records(knowledge, (row["ref"] for row in rows), scope, selected["source_cut"],
                       include_history=include_history, library_filter={"state": "all"}, select=select)
    originals = _records(knowledge, (row["object_ref"] for row in rows), scope, selected["source_cut"],
                        include_history=include_history, kind=kind, category=category, library_filter=library_filter, select=select)
    items = []
    for row in rows:
        item = deepcopy(objects.get(encoded(row["ref"])))
        original = originals.get(encoded(row["object_ref"]))
        if item is None or original is None:
            continue
        item.update(object=original, signals=row["signals"])
        if row.get("fragment"):
            item["_fragment"] = row["fragment"]
        elif row.get("excerpt_location"):
            item["excerpt_location"] = row["excerpt_location"]
        items.append(item)
    after = offset + len(rows)
    return {"items": items, "next_cursor": f"kd:{ident}:{after}" if after < len(selected["items"]) else None,
            "retrieval": selected["retrieval"], "source_cut": selected["source_cut"]}


def excerpts(knowledge, items, scope):
    """Read a result page's exact passages without one process per result."""
    bodies = [item for item in items if item["_fragment"]["field"] == "body"]
    fields = [item for item in items if item["_fragment"]["field"].startswith("/")]

    def apply(item, text):
        fragment = item.pop("_fragment")
        item["excerpt"] = text[:1000]
        item["excerpt_start"] = item.get("metadata", {}).get("start", 0) + fragment["start"]
        if fragment["field"] == "body":
            item["excerpt_location"] = {"ref": item["ref"], "offset": fragment["byte_start"]}

    for item in items:
        fragment = item["_fragment"]
        if fragment["field"] == "title":
            apply(item, item["title"][fragment["start"]:fragment["end"]])
    for start in range(0, len(fields), 100):
        batch = fields[start:start + 100]
        locations = [{"ref": item["ref"], "pointer": item["_fragment"]["field"],
                      "offset": item["_fragment"]["byte_start"]} for item in batch]
        contents = knowledge.universe.search_excerpts(locations, scope=scope)
        for item, content in zip(batch, contents["items"]):
            fragment = item.pop("_fragment")
            item.update(excerpt=content["excerpt"][:fragment["end"] - fragment["start"]],
                        excerpt_start=fragment["start"], excerpt_location=content["excerpt_location"])
    for start in range(0, len(bodies), 100):
        batch = bodies[start:start + 100]
        ranges = [{"ref": item["ref"], "offset": item["_fragment"]["byte_start"],
                   "limit": min(item["_fragment"]["byte_end"] - item["_fragment"]["byte_start"], 8192)}
                  for item in batch]
        contents = knowledge.universe.read_ranges(ranges, scope=scope, include_object=False)
        for item, content in zip(batch, contents["items"]):
            apply(item, base64.b64decode(content["data_base64"]).decode("utf-8", errors="replace"))
