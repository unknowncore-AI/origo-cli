"""Reading-sized tool views over unchanged Knowledge records and originals."""
from copy import deepcopy

from .task_catalog import PAGE_SIZE, SECTIONS as CATALOG_SECTIONS

_RECORD_FIELDS = {"scope", "sha256", "revision", "created_at", "updated_at"}
_READING_FIELDS = {"scope", "session_id", "operation_id", "context_key", "generation_version", "run_ids",
                   "source_run_ids", "completed_stages", "total_stages", "previous_scope"}


def _pick(value, names):
    return {name: deepcopy(value[name]) for name in names if name in value}


def _without(value, names):
    return {name: deepcopy(item) for name, item in value.items() if name not in names}


def _excerpt(value, field, limit):
    text = value.get(field)
    if isinstance(text, str) and len(text) > limit:
        value[field] = text[:limit].rstrip() + "…"
        value[field + "_truncated"] = True
    return value


def _file(value, working_directory=None):
    result = _without(value, {"sha256"})
    if working_directory is not None and value.get("relative_to") != "working_directory":
        from aros_research.workspace_layout import model_location
        for field, uri_field in (("path", "uri"), ("source_path", "source_uri")):
            if isinstance(value.get(field), str):
                result[field] = model_location(value[field], working_directory)
                result["relative_to"] = "working_directory"
                if isinstance(value.get(uri_field), str) and value[uri_field].startswith("workspace:///"):
                    result.pop(uri_field, None)
    return result


def _parsing(value, *, detailed=False, continuation=True, material_ref=None, media_type=None):
    document = value.get("document")
    if (not continuation and value.get("parser", {}).get("format") in {"html", "wikipedia"}
            and isinstance(document, dict) and isinstance(document.get("links"), list)):
        value = {**value, "document": {**{name: item for name, item in document.items() if name != "links"},
                                       "retained_link_count": len(document["links"])}}
    result = (_without(value, {"parser"}) if detailed else
              _pick(value, ("status", "title", "coverage", "next_parse_cursor", "next_source", "error", "ocr")))
    # Tools retain a callable cursor; automatic readers leave continuation to
    # their existing source owner and need only the coverage and source ranges.
    if not continuation:
        result.pop("next_parse_cursor", None)
        result.pop("next_source", None)
    elif material_ref:
        from .parsing import continuation_source
        source = continuation_source(material_ref, value, media_type=media_type)
        if source:
            result["next_source"] = source
    return result


def _coverage(value, *, detailed=False, working_directory=None, continuation=True):
    result = _without(value, {"scope", "context_key", "generation_version", "source_run_ids"})
    if isinstance(value.get("source_parsing"), dict):
        result["source_parsing"] = _parsing(value["source_parsing"], detailed=detailed, continuation=continuation)
    if isinstance(value.get("materials"), list):
        result["materials"] = [_material(item, detailed=detailed, working_directory=working_directory,
                                         continuation=continuation) for item in value["materials"]]
    if not continuation and isinstance(value.get("unparsed_source"), dict):
        result["unparsed_source"] = _without(value["unparsed_source"], {"parse_cursor"})
    if not continuation and isinstance(value.get("source_gaps"), list):
        for gap in result["source_gaps"]:
            if isinstance(gap.get("parsing"), dict):
                gap["parsing"] = _parsing(gap["parsing"], detailed=detailed, continuation=False)
    return result


def object_view(value, *, detailed=False, working_directory=None):
    """Keep authored metadata; omit repeated parser manifests in ordinary reads."""
    bibliography = value.get("metadata", {}).get("bibliography")
    if (not detailed and value.get("kind") == "reference" and isinstance(bibliography, dict)
            and isinstance(bibliography.get("csl"), dict) and isinstance(bibliography.get("imports"), list)):
        # Import snapshots repeat both CSL and provider fields. The current CSL
        # and each exact source remain available; detailed reads retain history.
        bibliography = {**bibliography, "imports": [
            {name: item for name, item in source.items() if name not in {"csl", "fields"}}
            for source in bibliography["imports"]]}
        value = {**value, "metadata": {**value["metadata"], "bibliography": bibliography}}
    if value.get("kind") in {"representation", "representation_part"}:
        metadata = value.get("metadata")
        if isinstance(metadata, dict):
            # Select the owned parser view before copying the object. A small
            # source page should not allocate the omitted link/unit inventory.
            metadata = {name: item for name, item in metadata.items() if detailed or name != "units"}
            if isinstance(metadata.get("parsing"), dict):
                from .layout import source_ref
                metadata["parsing"] = _parsing(metadata["parsing"], detailed=detailed, material_ref=source_ref(value))
            value = {**value, "metadata": metadata}
    result = _without(value, _RECORD_FIELDS)
    if isinstance(result.get("library"), dict):
        result["library"].pop("updated_at_ms", None)
    if isinstance(value.get("object"), dict):
        if value["object"].get("ref") == value.get("ref"):
            result.pop("object", None)
        else:
            result["object"] = _source(value["object"], working_directory)
            # A passage is selected by its original's library organization.
            result.pop("library", None)
    for field in ("file", "overview_file", "material_file", "representation_file"):
        if isinstance(result.get(field), dict):
            result[field] = _file(result[field], working_directory)
    if isinstance(result.get("overview_coverage"), dict):
        result["overview_coverage"] = _coverage(result["overview_coverage"], detailed=detailed, working_directory=working_directory)
    if isinstance(result.get("overview_applicability"), dict):
        result["overview_applicability"].pop("context_key", None)
    metadata = result.get("metadata")
    if isinstance(metadata, dict):
        # These fields are owned by the source parser. Other user metadata,
        # including scientific checksums and revision labels, stays intact.
        if value.get("kind") in {"representation", "representation_part"}:
            # Representation provenance owns this parser descriptor. Arbitrary
            # source metadata and author-provided fields elsewhere stay intact.
            for source in result.get("sources", []):
                if isinstance(source.get("parser"), dict):
                    source["parser"] = _pick(source["parser"], ("format", "implementation", "package"))
        if value.get("kind") in {"material_overview", "knowledge_synthesis", "knowledge_synthesis_part"}:
            metadata.pop("context_key", None)
            metadata.pop("generation_version", None)
            if isinstance(metadata.get("coverage"), dict):
                metadata["coverage"] = _coverage(metadata["coverage"], detailed=detailed, working_directory=working_directory)
        if value.get("kind") == "material" and isinstance(metadata.get("retrieval"), dict):
            retrieval = metadata["retrieval"]
            if {"sha256", "size_bytes", "media_type"} <= retrieval.keys():
                metadata["retrieval"] = _without(retrieval, {"sha256", "etag", "last_modified", "revalidated"})
        if value.get("kind") == "material" and metadata.get("archive_ref") and metadata.get("collection"):
            metadata.pop("archive_reading", None)
    return result


def _source(value, working_directory=None):
    if value is None:
        return None
    result = _pick(value, ("ref", "title", "kind", "media_type", "size_bytes", "index_coverage",
                           "collection_location", "collection_location_count", "library"))
    if isinstance(result.get("library"), dict):
        result["library"].pop("updated_at_ms", None)
    if isinstance(value.get("file"), dict):
        result["file"] = _file(value["file"], working_directory)
    return result


def _material(value, *, detailed=False, working_directory=None, continuation=True):
    """A source binding in a reading/result, not an arbitrary author dictionary."""
    result = _without(value, {"scope", "representation_scope", "overview_scope", "context_key",
                              "source_run_ids", "generation_version"})
    for field in ("file", "material_file", "representation_file", "overview_file"):
        if isinstance(result.get(field), dict):
            result[field] = _file(result[field], working_directory)
    if isinstance(result.get("parsing"), dict):
        result["parsing"] = _parsing(result["parsing"], detailed=detailed, continuation=continuation,
                                     material_ref=value.get("material_ref"), media_type=value.get("media_type"))
    if isinstance(result.get("coverage"), dict):
        result["coverage"] = _coverage(result["coverage"], detailed=detailed, working_directory=working_directory,
                                       continuation=continuation)
    if isinstance(result.get("collection"), dict):
        result["collection"] = _without(result["collection"], {"scope"})
    return result


def _reading(value, *, detailed=False, working_directory=None):
    if isinstance(value.get("owner"), dict) and value["owner"].get("kind") == "user_knowledge":
        # The user task remains addressable by operation_id; its model choice,
        # allowance owner and original input are held by the durable task.
        result = _pick(value, ("operation_id", "kind", "status", "waiting_reason", "error"))
        result["result"] = (_reading(value["result"], detailed=detailed, working_directory=working_directory)
                            if isinstance(value.get("result"), dict) else value.get("result"))
        return result
    result = _without(value, _READING_FIELDS)
    if isinstance(result.get("coverage"), dict):
        result["coverage"] = _coverage(result["coverage"], detailed=detailed, working_directory=working_directory)
    for field in ("overview_file", "synthesis_file"):
        if isinstance(result.get(field), dict):
            result[field] = _file(result[field], working_directory)
    if isinstance(result.get("materials"), list):
        result["materials"] = [_material(item, detailed=detailed, working_directory=working_directory) for item in result["materials"]]
    if "source_jobs" in result:
        result["source_jobs"] = [_reading(item, detailed=detailed, working_directory=working_directory) for item in result["source_jobs"]]
    if isinstance(result.get("current_reading"), dict):
        result["current_reading"].pop("stage_id", None)
    return result


def overview_input(value):
    """Render owned reading fields without changing source manifests or prose."""
    result = dict(value)
    result["source"] = object_view(_without(value["source"], {
        "material_sha256", "parsed_sha256", "representation_scope"}))
    result["parsing"] = _parsing(value["parsing"], detailed=True, continuation=False)
    result["inputs"] = []
    for item in value["inputs"]:
        projected = _material(item, detailed=True, continuation=False)
        if isinstance(item.get("sources"), list):
            projected["sources"] = [_material(source, detailed=True, continuation=False) for source in item["sources"]]
        result["inputs"].append(projected)
    return result


def synthesis_input(value):
    """Project owned source envelopes, retaining exact callable read scopes."""
    def source(item):
        projected = _material(item, detailed=True, continuation=False)
        read = item.get("read")
        scoped_read = (isinstance(read, dict) and read.get("action") == "read"
                       and isinstance(read.get("ref"), dict) and isinstance(read.get("scope"), dict))
        for name in ("scope", "representation_scope", "overview_scope"):
            # Historical/merge refs have no read handle. Distinct source scopes
            # also remain necessary when the handle reads another project.
            if name in item and (not scoped_read or item[name] != read["scope"] or
                    (name == "scope" and item.get("source_ref") is not None and item["source_ref"] != read["ref"])):
                projected[name] = deepcopy(item[name])
        if isinstance(item.get("source_parsing"), dict):
            projected["source_parsing"] = _parsing(item["source_parsing"], detailed=True, continuation=False)
        if isinstance(item.get("source_overview"), dict):
            projected["source_overview"] = source(item["source_overview"])
        return projected

    return {**value, "inputs": [source(item) for item in value["inputs"]]}


def _acquired(value, *, detailed=False, working_directory=None):
    result = _pick(value, ("ordinal", "status", "source", "parts", "reused", "error", "collection"))
    for field in ("material", "representation"):
        if field in value:
            result[field] = _source(value[field], working_directory)
    if isinstance(value.get("parsing"), dict):
        material = value.get("material") or {}
        result["parsing"] = _parsing(value["parsing"], detailed=detailed,
                                     material_ref=material.get("ref"), media_type=material.get("media_type"))
    if isinstance(value.get("retrieval"), dict):
        result["retrieval"] = _pick(value["retrieval"], ("final_url", "http_status", "error"))
    document = (value.get("parsing") or {}).get("document")
    if not detailed and isinstance(document, dict):
        declarations = [link for link in document.get("links", [])
                        if link.get("origin") in {"html_meta:citation_pdf_url", "html_link:alternate"}]
        if declarations:
            from .material_identity import document_links
            links = document_links({**document, "links": declarations}, (value.get("retrieval") or {}).get("final_url"))
            urls = list(dict.fromkeys(link["url"] for link in links))
            result["parsing"]["full_text_links"] = [
                {"url": url, "media_type": "application/pdf"} for url in urls[:PAGE_SIZE]]
            if len(urls) > PAGE_SIZE:
                result["parsing"]["full_text_links_truncated"] = True
    if isinstance(value.get("semantic_representation"), dict):
        result["semantic_representation"] = _reading(value["semantic_representation"], detailed=detailed, working_directory=working_directory)
    if isinstance(result.get("collection"), dict):
        result["collection"] = _without(result["collection"], {"scope"})
    return result


def _task(value, *, detailed=False, working_directory=None):
    result = _without(value, {"scope", "session_id", "loop_id", "created_at", "updated_at", "usage", "snapshot", "spec", "native_task_id", "receipt_id", *CATALOG_SECTIONS})
    for section in CATALOG_SECTIONS:
        if isinstance(value.get(section), list):
            items = value[section][:PAGE_SIZE] if value.get("catalog") else value[section]
            result[section] = _catalog_items(section, items, detailed=detailed, working_directory=working_directory)
        if result.get("catalog") and (section != "organization" or section in value):
            total = len(value.get(section, []))
            result["catalog"].setdefault(section, {"total": total,
                "next_offset": PAGE_SIZE if total > PAGE_SIZE else None})
    if isinstance(result.get("result"), dict):
        # Result text, assets and native source handles are already projected by
        # the observation owner. Never recursively edit their authored content.
        result["result"].pop("usage", None)
    if isinstance(result.get("coverage"), dict):
        result["coverage"] = _coverage(result["coverage"], detailed=detailed, working_directory=working_directory)
    return result


def _catalog_items(section, items, *, detailed=False, working_directory=None):
    if section == "materials":
        return [_material(item, detailed=detailed, working_directory=working_directory) for item in items]
    if section == "syntheses":
        return [_reading(item, detailed=detailed, working_directory=working_directory) for item in items]
    result = deepcopy(items)
    if section == "documents" and working_directory is not None:
        from aros_research.workspace_layout import model_location
        for document in result:
            if (isinstance(document.get("path"), str) and document["path"]
                    and document.get("relative_to") != "working_directory"):
                document["path"] = model_location(document["path"], working_directory)
                document["relative_to"] = "working_directory"
    return result


def _bibliography_entry(value, *, read=False):
    record = object_view(value["object"])
    metadata = record.get("metadata")
    if isinstance(metadata, dict):
        # The editable CSL is returned once. Import snapshots remain available
        # through the exact source refs rather than repeating their history here.
        metadata.pop("bibliography", None)
        if not metadata:
            record.pop("metadata", None)
    result = {"object": record, "citation_key": value["citation_key"]}
    if read:
        result.update(csl=deepcopy(value["csl"]), attachments=deepcopy(value["attachments"]))
    return result


def _document(value):
    from .citation_settings import read
    metadata = value["object"].get("metadata", {})
    if "citations" not in value:
        value["citations"] = read(metadata)
    for field in ("profile", "citations"):
        if field in value:
            metadata.pop("document_" + field, None)
    if not metadata:
        value["object"].pop("metadata", None)
    return value


def result_view(action, value, *, detailed=False, working_directory=None):
    """Full versions remain readable by ref; discovery does not repeat their bodies."""
    if not isinstance(value, dict):
        return deepcopy(value)
    if action == "result":
        return {**_without(value, {"items"}), "items": _catalog_items(value["section"], value["items"],
            detailed=detailed, working_directory=working_directory)}
    if action == "collection":
        def collection(item):
            result = _without(item, {"scope", "updated_at_ms"})
            if "object" in result:
                result["object"] = object_view(item["object"], detailed=detailed,
                    working_directory=working_directory)
            if "membership" in result:
                result["membership"].pop("updated_at_ms", None)
            return result
        return ({**_without(value, {"scope"}), "items": [collection(item) for item in value["items"]]}
                if "items" in value else collection(value))
    if action == "cite" and not detailed:
        return _without(value, {"scope", "text"})
    if action == "reference":
        return _bibliography_entry(value, read=detailed)
    if action in {"library", "organize"}:
        if "items" in value:
            return {**_without(value, {"scope"}), "items": [object_view(item, detailed=detailed,
                working_directory=working_directory) for item in value["items"]]}
        return object_view(value, detailed=detailed, working_directory=working_directory)
    if action in {"annotations", "annotate", "annotation_read"}:
        def annotation(item):
            result = {**_without(item, {"scope"}), "object": object_view(item["object"],
                detailed=detailed, working_directory=working_directory)}
            result["object"].get("metadata", {}).pop("annotation", None)
            if action == "annotate":
                result.pop("text", None)
            elif action == "annotations" and not detailed:
                _excerpt(result, "text", 1500)
            return result
        return ({**_without(value, {"scope"}), "items": [annotation(item) for item in value["items"]]}
                if action == "annotations" else annotation(value))
    if action in {"bibliography_read", "bibliography_save"}:
        return _bibliography_entry(value, read=action == "bibliography_read")
    if action == "bibliography_import":
        result = _without(value, {"scope"})
        result["items"] = [_bibliography_entry(item) for item in value["items"]]
        return result
    if action == "save":
        from aros_research.workspace_layout import model_location
        record = object_view(value["object"], detailed=detailed, working_directory=working_directory)
        return _document({"object": record,
                "path": model_location(value["path"], working_directory) if working_directory else value["path"],
                "relations": deepcopy(value["relations"]), **_pick(value, ("profile", "citations"))})
    if action in {"find", "query", "history", "entries"}:
        result = _without(value, {"scope", "items"})
        result["items"] = [object_view(item, detailed=detailed, working_directory=working_directory) for item in value["items"]]
        return result
    if action == "read":
        result = _without(value, {"scope", "object"} if isinstance(value.get("object"), dict) else {"scope"})
        if isinstance(value.get("object"), dict):
            result["object"] = object_view(value["object"], detailed=detailed, working_directory=working_directory)
            if value["object"].get("kind") in {"note", "topic"}:
                _document(result)
        if isinstance(result.get("text"), str):
            result.pop("data_base64", None)
        return result
    if action == "map":
        items = []
        for item in value["items"]:
            result = _pick(item, ("title", "summary", "overview_ref", "material_ref", "representation_ref"))
            result["coverage"] = _coverage(item["coverage"], detailed=detailed, working_directory=working_directory)
            result["applicability"] = _pick(item["applicability"], ("detail", "request_specific"))
            items.append(result if detailed else _excerpt(result, "summary", 600))
        return {"items": items, "next_cursor": value["next_cursor"], "unavailable": value["unavailable"]}
    if action == "search":
        # Providers' result arrays duplicate the already merged search hits.
        return {**_without(value, {"scope"}),
                "providers": [{key: deepcopy(item) for key, item in provider.items()
                               if key not in {"results", "observed_at", "query"}} for provider in value["providers"]],
                "results": [deepcopy(item) if detailed else _excerpt({key: deepcopy(field) for key, field in item.items()
                            if key not in {"discovery", "source", "rank", "content_status", "source_metadata"}
                            and field not in (None, "", [])}, "snippet", 500)
                            for item in value["results"]]}
    if action == "acquire":
        result = {**_without(value, {"scope"}),
                  "items": [_acquired(item, detailed=detailed, working_directory=working_directory) for item in value["items"]]}
        if isinstance(value.get("organization"), dict):
            result["organization"] = _reading(value["organization"], detailed=detailed,
                                               working_directory=working_directory)
        return result
    if action == "ingest":
        result = _acquired(value, detailed=detailed, working_directory=working_directory)
        if isinstance(value.get("interpretation_acquisition"), dict):
            result["interpretation_acquisition"] = result_view("acquire", value["interpretation_acquisition"], detailed=detailed,
                                                             working_directory=working_directory)
        return result
    if action in {"overview", "synthesize"}:
        result = _reading(value, detailed=detailed, working_directory=working_directory)
        if action == "synthesize":
            # The saved tool receipt also identifies this task's contribution.
            result.update(_pick(value, ("operation_id", "scope")))
        return result
    if action in {"investigate", "interpret", "status", "wait", "input", "pause", "resume", "cancel", "continue"}:
        return _task(value, detailed=detailed, working_directory=working_directory)
    return _without(value, {"scope"})
