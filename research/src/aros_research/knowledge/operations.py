from copy import deepcopy

from ..tool_projection import project as project_operations


OPERATIONS = {
    "providers": {"fields": ('detail',), "description": "List configured external search providers."},
    "find": {"fields": ("query", "kind", "category", "filter", "cursor", "limit", "detail"),
        "description": "Find retained materials, notes, topics and references; follow next_cursor."},
    "read": {"fields": ("ref", "offset", "limit", "pointer", "original", "detail"), "required": ("ref",),
        "description": "Read one exact original or parsed source ref; follow next_offset for more."},
    "entries": {"fields": ("ref", "path", "cursor", "limit", "detail"), "required": ("ref",),
        "description": "Browse the members of one frozen material collection; follow next_cursor."},
    "ingest": {"fields": ("path", "title", "kind", "object_id", "base_version", "sources", "metadata", "text_representation", "detail"),
        "required": ("path",), "description": "Retain an existing local file, with optional separate text representation."},
    "save": {"fields": ('kind', 'title', 'text', 'base_ref', 'sources', 'relations', 'metadata', 'profile', 'citations', 'expected_file_text', 'path', 'detail', 'working_text'),
        "required": ("kind", "title", "text"),
        "description": "Save a complete Markdown note or topic with retained evidence; base_ref selects the version to revise."},
    "reference": {"fields": ("csl", "attachments", "base_ref", "detail"), "required": ("csl",),
        "description": "Save CSL bibliographic data and optional retained attachments as a citable entry; base_ref revises an entry."},
    "history": {"fields": ("object_id", "cursor", "limit", "detail"), "required": ("object_id",),
        "description": "List the retained versions of one object; follow next_cursor."},
    "related": {"fields": ('ref', 'cursor', 'limit', 'direction', 'predicate', 'through', 'target_history', 'detail'), "required": ("ref",),
        "description": "Follow relationships to or from an exact source version; follow next_cursor."},
    "investigate": {"fields": ('question', 'sources', 'materials', 'context', 'background', 'inquiries', 'detail', 'requirements'),
        "description": "Delegate a knowledge question with relevant inputs, or submit independent inquiries in parallel."},
    "interpret": {"fields": ('question', 'sources', 'context', 'background', 'detail', 'requirements'), "required": ("question",),
        "description": "Request a visual reading with source paths, pages or native image context."},
    "acquire": {"fields": ("sources", "operation_id", "background", "after", "limit", "detail"),
        "description": "Acquire originals and parsed text. Supply sources for new work or operation_id to read accepted work. Follow the returned read handle to refresh pending materials or next_after for the next page."},
    "query": {"fields": ("query", "kind", "category", "mode", "include_history", "filter", "cursor", "limit", "detail"),
        "description": "Search retained material with keyword, semantic and relation retrieval; follow next_cursor."},
    "search": {"fields": ("query", "queries", "providers", "operation_id", "offset", "limit", "detail"),
        "description": "Search external providers with query or independent queries. Read saved results with operation_id and offset, without resubmitting query, queries or providers."},
    "overview": {"fields": ('material_ref', 'representation_ref', 'question', 'context', 'detail', 'requirements', 'sources'), "required": ("material_ref",),
        "description": "Interpret one selected material version. Supply its representation_ref when available; an exact collection manifest can be read through its frozen members. Retain completed sections when requesting more detail."},
    "synthesize": {"fields": ('materials', 'question', 'context', 'previous_ref', 'detail', 'requirements', 'sources'), "required": ("materials", "question"),
        "description": "Compare explicitly selected material versions for a question. Read exact parsed sources; saved overviews are expandable secondary interpretations. previous_ref compares an earlier synthesis without implicitly adding its old materials."},
    "map": {"fields": ("kind", "cursor", "limit", "detail"),
        "description": "Browse published material summaries and their exact source refs; follow next_cursor."},
    "result": {"fields": ("task_id", "source_run_id", "section", "offset", "limit", "detail"), "required": ("task_id",),
        "description": "Read a saved contribution directory for one task and completed Run; follow its section and page handles."},
    "status": {"fields": ("task_id", "detail"), "required": ("task_id",),
        "description": "Read an existing task and its saved contribution handles."},
    "wait": {"fields": ("task_id", "detail"), "required": ("task_id",),
        "description": "Wait for an existing task's contribution or return its current blocker."},
    "input": {"fields": ("task_id", "text", "message", "detail"), "required": ("task_id",),
        "description": "Supply text or a native user message to an existing task."},
    "continue": {"fields": ("task_id", "text", "message", "source_run_id", "detail"), "required": ("task_id",),
        "description": "Continue an existing contribution with text or a native user message."},
    "pause": {"fields": ("task_id", "detail"), "required": ("task_id",), "description": "Pause an existing task."},
    "resume": {"fields": ("task_id", "detail"), "required": ("task_id",), "description": "Resume an existing task."},
    "cancel": {"fields": ("task_id", "detail"), "required": ("task_id",), "description": "Cancel an existing task."},
    "library": {"fields": ("ref", "query", "kind", "category", "filter", "cursor", "limit", "detail"),
        "description": "Browse favorites, labels and archive/trash, or read management state for one ref."},
    "organize": {"fields": ("ref", "state", "favorite", "labels", "add_labels", "remove_labels", "expected_revision", "detail"), "required": ("ref",),
        "description": "Update a source's library state without rewriting it; parsed refs select their original."},
    "annotations": {"fields": ("ref", "cursor", "limit", "detail"), "required": ("ref",),
        "description": "List comments linked to one exact source ref; follow next_cursor."},
    "annotate": {"fields": ("source_ref", "text", "anchor", "title", "base_ref", "detail"), "required": ("source_ref", "text"),
        "description": "Save a comment linked to source_ref, with optional original quote or location in anchor."},
    "cite": {"fields": ("document_ref", "text", "citations", "detail"),
        "description": "Render a complete document_ref or supplied Markdown text with citation settings. Returns citations and bibliography; detail=detailed includes the formatted body."},
    "citation_styles": {"fields": ('detail',), "description": "List available CSL styles and defaults."},
    'coverage': {"fields": ('assessments', 'coverage_id', 'detail', 'expected_revision', 'question', 'requirements'), "description": 'coverage reads or updates a material requirement set and its evidence; revisions require expected_revision.'},
    'gap_search': {"fields": ('coverage_id', 'detail', 'limit', 'providers', 'query', 'requirement_ids'), "description": 'gap_search searches selected unmet material requirements.'},
}

COLLECTION_OPERATIONS = {
    "list": {"fields": ("parent_ref", "member_ref", "filter", "cursor", "limit", "detail"),
        "description": "Browse roots, children or containing collections; filter.collection_ref with library/find/query selects members.",
        "properties": {
            "parent_ref": {"description": "For collection list: exact parent whose children to browse; omit for roots."},
            "member_ref": {"description": "For collection list: show collections containing this source."}}},
    "read": {"fields": ("ref", "detail"), "required": ("ref",),
        "description": "Read one exact collection ref."},
    "save": {"fields": ("title", "description", "parent_ref", "base_ref", "detail"),
        "required": ("title", "description", "parent_ref"),
        "description": "Save a collection with title, description and parent_ref; base_ref selects the version to revise.",
        "properties": {
            "title": {"description": "For collection save: complete title, including revisions."},
            "parent_ref": {"description": "For collection save: exact parent ref, or null for a root."}}},
    "member": {"fields": ("collection_ref", "member_ref", "present", "expected_revision", "detail"),
        "required": ("collection_ref", "member_ref", "present"),
        "description": "Add or remove one source membership without changing source content.",
        "properties": {
            "member_ref": {"description": "For collection member: source to add or remove; parsed refs select their original."},
            "expected_revision": {"description": "For collection member: optional revision of this exact collection/member pair."}}},
}

FIELD_DESCRIPTIONS = {
    "ref": "Copy the complete supplied exact ref unchanged. Universe refs use origin, object_id and version_id. Native observation and memory refs retain kind and every owner-provided source/version field.",
    "filter": "Filter retained material by state, favorites, labels or collection membership; include_descendants includes child collections.",
    "category": "Retained original, note, topic or reference category. Parsed passages keep their original material category; all excludes processing records.",
    "context": "Relevant native content blocks, source excerpts, observations or images. Current research goals are supplied automatically.",
    "sources": "Known sources relevant to the question, using their supplied paths, URLs or exact retained references.",
    "message": "Native user content instead of text for this task.",
    "base_ref": "Exact saved document, annotation, reference or collection version being revised; omit to create. Unchanged provenance is retained.",
    "citations": "CSL style, optional locale (default en-US), and exact reference bindings. Keys contain no whitespace or [];,@. Omit to retain document settings; supplied settings replace them.",
}

ACTION_DESCRIPTIONS = {
    "expected_revision": {
        "organize": "For organize: optional library.revision condition for full replacement; omit for independent add_labels/remove_labels intents."},
    "path": {
        "ingest": "For ingest: existing local file relative to the current working directory, including ../ paths to shared research areas.",
        "save": "For save: optional Markdown path under Knowledge/notes/ or Universe/topics/, relative to the research root; revisions retain the existing file. Current-directory paths and workspace:/// paths are also accepted.",
        "entries": "For entries: directory within the frozen collection; empty selects its root."},
    "question": {
        "investigate": "For investigate: the knowledge question or organization goal, its scope and desired result.",
        "interpret": "For interpret: the question to answer from the supplied visual sources.",
        "overview": "For overview: optional question or reading goal for the selected material.",
        "synthesize": "For synthesize: the question to resolve by comparing the selected material versions."},
    "materials": {
        "investigate": "For investigate: exact retained source versions; representation_ref may be null for an original without parsed text.",
        "synthesize": "For synthesize: exact retained material versions and optional saved overviews. Original sources remain available through their references."},
    "background": {
        "investigate": "For investigate: return immediately and deliver the contribution when ready.",
        "interpret": "For interpret: return immediately and deliver the visual reading when ready.",
        "acquire": "For acquire: accept sources immediately and return operation_id plus a material page; refresh that page while remaining sources continue."},
    "text": {
        "save": "For save: complete Markdown note/topic, never a paginated excerpt.",
        "cite": "For cite: complete Markdown document, including unsaved editor text; never a paginated excerpt.",
        "annotate": "For annotate: the source comment.",
        "input": "For input: new information for the existing task, instead of message.",
        "continue": "For continue: the follow-up question or correction, instead of message."},
    "kind": {
        "find": "For find: retained object kind.", "query": "For query: retained object kind.",
        "library": "For library: retained object kind.", "ingest": "For ingest: retained object kind, default material.",
        "save": "For save: note or topic.", "map": "For map: session selects this Session; otherwise browse visible material."},
    "title": {
        "ingest": "For ingest: optional source title.", "save": "For save: complete title, including revisions.",
        "annotate": "For annotate: optional comment title."},
    "sources": {
        "acquire": "For a new acquire: URLs, paths or retained source references. For partial parsing, pass parsing.next_source unchanged; older responses use material.ref and parsing.next_parse_cursor with the same parsing options.",
        "ingest": "For ingest: retained source provenance for the local file.",
        "save": "For save: exact evidence references with origin, object_id and version_id.",
        "investigate": "For investigate: known URLs, paths or retained sources relevant to the question.",
        "interpret": "For interpret: selected visual source paths or pages."},
    "operation_id": {
        "search": "For search: accepted search to read with offset/limit, without query, queries or providers.",
        "acquire": "For acquire: accepted acquisition to read with after/limit, without sources."},
    "source_run_id": {
        "result": "For result: exact completed Run identified by the saved contribution.",
        "continue": "For continue: exact completed Run to follow up from status/wait."},
    "limit": {
        "read": "For read: page size, default 8192 and maximum 32768; original files use bytes and native text readers use characters.",
        "search": "For a new search: results per query and provider, default 5 and maximum 10. For accepted search pages: default 20 and maximum 100; follow next_offset.",
        "acquire": "For acquire pages: material count, default 20 and maximum 200.",
        "entries": "For entries: member count, default 50.",
        "result": "For result: item count, default 20 and maximum 100.",
        **{action: "Page size, at most 20 items." for action in ("find", "query", "history", "related", "map", "library", "annotations", "collection")}},
}


def project_tool(tool, actions=None):
    operations = deepcopy(OPERATIONS)
    fields = tool.get("input_schema", {}).get("properties", {})
    if not {"operation_id", "after"} <= fields.keys():
        operations["acquire"]["fields"] = tuple(name for name in operations["acquire"]["fields"] if name != "background")
    if "collection_action" in fields:
        collection = project_operations(tool, COLLECTION_OPERATIONS, selector="collection_action")
        schema = collection["input_schema"]
        schema["properties"].pop("action", None)
        schema["properties"]["collection_action"]["description"] = (
            "Collection operation." + (" Defaults to list." if "list" in fields["collection_action"].get("enum", []) else ""))
        operations["collection"] = {"fields": tuple(schema["properties"]),
            "required": tuple(name for name in schema.get("required", []) if name not in {"action", "collection_action"}),
            "description": collection["description"], "properties": schema["properties"]}
    for action, operation in operations.items():
        properties = operation.setdefault("properties", {})
        for name in operation["fields"]:
            description = ACTION_DESCRIPTIONS.get(name, {}).get(action, FIELD_DESCRIPTIONS.get(name))
            if description:
                properties.setdefault(name, {})["description"] = description
    return project_operations(tool, operations, actions)
