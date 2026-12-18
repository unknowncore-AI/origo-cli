"""Task-facing search over originals, exact passages and maintained knowledge."""
import base64
import re
import unicodedata


def natural_terms(query):
    # The native index represents CJK as adjacent characters. Overlapping pairs
    # retrieve meaningful fragments of an unsegmented question without requiring
    # its complete sentence to occur verbatim or downloading a language model.
    ranges = r"\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\u3040-\u30ff\u31f0-\u31ff\uac00-\ud7af"
    cjk = "[" + ranges + "]+"
    terms = []
    for token in re.findall(cjk + r"|[^\W" + ranges + "]+", unicodedata.normalize("NFC", query.lower())):
        if re.fullmatch(cjk, token) and len(token) > 2:
            terms.extend(token[index:index + 2] for index in range(len(token) - 1))
        else:
            terms.append(token)
    return list(dict.fromkeys(terms))


def _structured_record(item):
    media = item["media_type"].split(";", 1)[0].lower()
    return item["kind"] in {"material_overview", "knowledge_synthesis"} and (media == "application/json" or media.endswith("+json"))


def expression(query, syntax):
    if syntax not in {"literal", "fts"}:
        raise ValueError("Search syntax must be literal or fts")
    terms = re.findall(r"\w+", query, re.UNICODE)
    if query.strip() and not terms:
        raise ValueError("Query contains no searchable terms")
    return (" AND ".join('"' + term + '"' for term in terms) if syntax == "literal" else query), terms


def excerpts(knowledge, page, scope, terms):
    from ._storage import encoded
    from .semantic_query import excerpts as semantic_excerpts
    from .semantic_index import is_collection
    for item in page["items"]:
        if is_collection(item):
            # Also cover pages prepared by the previous source projection.
            item.pop("_fragment", None)
    passages = [item for item in page["items"] if "_fragment" in item]
    located = [item for item in page["items"] if "_fragment" not in item
               and item.get("excerpt_location", {}).get("ref")]
    missing = [item for item in located if "excerpt" not in item]
    for start in range(0, len(missing), 100):
        batch = missing[start:start + 100]
        excerpts = knowledge.universe.search_excerpts([item["excerpt_location"] for item in batch], scope=scope)
        for item, result in zip(batch, excerpts["items"]):
            item.update(result)
    ordinary = [item for item in page["items"] if "_fragment" not in item
                and not item.get("excerpt_location", {}).get("ref")
                and "excerpt" not in item]
    readable = [item for item in ordinary if
                not is_collection(item) and
                not _structured_record(item) and
                (item["media_type"].startswith("text/") or "json" in item["media_type"])]
    texts = {}
    if readable:
        # Catalog entries without a match location get a bounded preview.
        # Exact search hits above read their original locations instead.
        remaining = [item["ref"] for item in readable]
        buffers = {encoded(ref): bytearray() for ref in remaining}
        for offset in range(0, 262144, 65536):
            contents = knowledge.universe.request({"op": "read_batch", "scope": scope,
                "refs": remaining, "offset": offset, "limit": 65536})
            remaining = []
            for item in contents["items"]:
                buffer = buffers[encoded(item["ref"])]
                buffer.extend(base64.b64decode(item["data_base64"]))
                text = buffer.decode("utf-8", errors="replace")
                if item["next_offset"] is not None and not any(re.search(re.escape(term), text, re.IGNORECASE) for term in terms):
                    remaining.append(item["ref"])
            if not remaining:
                break
        texts = {key: value.decode("utf-8", errors="replace") for key, value in buffers.items()}
    semantic_excerpts(knowledge, passages, scope)
    for item in ordinary:
        # The manifest is navigation. Native FTS owns its title/path projection;
        # do not place its hashes, scopes and reference JSON in a model excerpt.
        structured_record = _structured_record(item)
        text = item["title"] if is_collection(item) or structured_record else texts.get(encoded(item["ref"]), "")
        # Search case-insensitively without casefold changing the string's offsets.
        matches = [re.search(re.escape(term), text, re.IGNORECASE) for term in terms]
        start = max(0, min((match.start() for match in matches if match), default=0) - 150)
        item["excerpt"] = text[start:start + 1000]
        item["excerpt_start"] = item.get("metadata", {}).get("start", 0) + start
        if encoded(item["ref"]) in texts:
            prefix = text[:start].encode("utf-8")
            if buffers[encoded(item["ref"])].startswith(prefix):
                item["excerpt_location"] = {"ref": item["ref"], "offset": len(prefix)}
    return page


def query(knowledge, query="", *, scope, cursor=None, limit=20, syntax="literal", include_history=False,
          request_context=None, category=None, kind=None, include_content=True, mode="auto", library_filter=None):
    if mode not in {"auto", "keyword", "semantic"}:
        raise ValueError("Search mode must be auto, keyword or semantic")
    search, terms = expression(query, syntax)
    # New automatic lexical pages use relevance over any question term. Old raw
    # cursors keep their original strict query and watermark after an upgrade.
    natural = bool(search) and mode == "auto" and syntax == "literal" and (
        cursor is None or cursor.startswith(("ka:", "kd:")))
    if natural:
        terms = natural_terms(query)
        search = " OR ".join('"' + term + '"' for term in terms)
    if cursor and cursor.startswith("ka:"):
        cursor = cursor[3:]

    def lexical(**options):
        return knowledge.universe.discover(search, scope=scope, kind=kind, category=category,
            include_history=include_history, **filters,
            **({"terms": terms} if natural else {}), **options)
    from .semantic import KnowledgeSemantic
    semantic = KnowledgeSemantic(knowledge)
    # Result retrieval needs availability, not a full count of the ingestion backlog.
    # The dedicated status view still reports that exact count when requested.
    status = semantic.get(scope, include_pending_count=False)
    retrieval = {"mode": "keyword", "semantic_available": status["configured"] and status["indexed"] > 0,
                 "semantic_indexed": status["indexed"], "semantic_pending": status["pending"]}
    filters = {"library_filter": library_filter} if library_filter is not None else {}
    if not search:
        page = knowledge.universe.find(scope=scope, kind=kind,
            category=category if category is not None or kind is not None else "all",
            cursor=cursor, limit=limit, **filters)
    elif cursor and not cursor.startswith("kd:"):
        # A saved keyword page keeps its source cut even if semantic indexing
        # or the configured service becomes available between page requests.
        if mode == "semantic":
            raise ValueError("This cursor belongs to keyword retrieval; start a new semantic query")
        page = lexical(cursor=cursor, limit=limit)
    elif (cursor and cursor.startswith("kd:")) or (mode != "keyword" and syntax != "fts" and retrieval["semantic_available"]):
        from .embeddings import EmbeddingError
        from .semantic_query import page as semantic_page
        retrieval["mode"] = "semantic" if mode == "semantic" else "hybrid"
        try:
            page = semantic_page(knowledge, semantic, query, search, scope=scope, syntax=syntax, mode=mode,
                kind=kind, category=category, include_history=include_history, cursor=cursor, limit=limit,
                retrieval=retrieval, **filters)
            retrieval = page["retrieval"]
        except EmbeddingError as error:
            if mode != "auto":
                raise
            retrieval.update(mode="keyword", semantic_error={
                "code": error.code, "message": str(error), "retryable": error.retryable})
            page = lexical(limit=limit)
    elif mode == "semantic":
        raise ValueError("Semantic search needs a configured embedding model and prepared index")
    else:
        page = lexical(cursor=cursor, limit=limit)
    if natural and retrieval["mode"] == "keyword":
        retrieval["ranking"] = "scoped_terms"
        if page.get("next_cursor"):
            page["next_cursor"] = "ka:" + page["next_cursor"]
    if include_content:
        page = excerpts(knowledge, page, scope, terms)
        files = knowledge._files()
        if files:
            from ._storage import encoded
            refs = [ref for item in page["items"] for name in ("material_ref", "representation_ref")
                    if (ref := item.get("metadata", {}).get(name))]
            bindings = files.lookup_many(refs)
            for item in page["items"]:
                for name in ("material", "representation"):
                    ref = item.get("metadata", {}).get(name + "_ref")
                    if ref:
                        item[name + "_file"] = bindings.get(encoded(ref))
        page = knowledge.annotate_overviews(page, scope=scope, request_context=request_context)
    else:
        for item in page["items"]:
            item.pop("_fragment", None)
            item.pop("excerpt", None)
            item.pop("excerpt_start", None)
    return {**page, "query": query, "syntax": syntax, "content_included": include_content,
            "coverage": (("Ranked selection of up to 300 candidate objects. " if retrieval["mode"] != "keyword" else "")
                         + "Retained originals and knowledge with exact source locations; indexing does not establish reading coverage."),
            "retrieval": retrieval}
