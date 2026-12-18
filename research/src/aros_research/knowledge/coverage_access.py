"""Shared Knowledge coverage contract; authentication and delivery belong to callers."""

REF = {"type": "object", "properties": {key: {"type": "string"}
       for key in ("origin", "object_id", "version_id")},
       "required": ["origin", "object_id", "version_id"], "additionalProperties": False}
IDENTIFIER = {"type": "object", "properties": {
    "scheme": {"type": "string"}, "value": {"type": "string"}},
    "required": ["scheme", "value"], "additionalProperties": False}
QUOTE = {"type": "object", "properties": {
    "offset": {"type": "integer", "minimum": 0, "description": "UTF-8 byte offset in representation_ref."},
    "text": {"type": "string", "minLength": 1}},
    "required": ["offset", "text"], "additionalProperties": False}
RELATION = {"type": "object", "properties": {
    "predicate": {"type": "string"}, "target_requirement_id": {"type": "string"}},
    "required": ["predicate", "target_requirement_id"], "additionalProperties": False}
REQUIREMENT = {"type": "object", "properties": {
    "id": {"type": "string"}, "description": {"type": "string"},
    "content": {"type": "string", "enum": ["original", "metadata", "text", "full_text"]},
    "identifiers": {"type": "array", "items": IDENTIFIER},
    "title": {"type": "string", "description": "Exact document title, not a topical keyword."},
    "material_ref": REF,
    "source_urls": {"type": "array", "items": {"type": "string"}},
    "source_domains": {"type": "array", "items": {"type": "string"}},
    "relations": {"type": "array", "items": RELATION}},
    "required": ["id", "description"], "additionalProperties": False}
MATERIAL = {"type": "object", "properties": {
    "material_ref": REF, "representation_ref": REF,
    "quotes": {"type": "array", "items": QUOTE},
    "content_scope": {"type": "string", "enum": ["full_text", "abstract", "metadata", "excerpt", "unknown"],
                      "description": "Researcher's assessment of the source, separate from parser completeness."}},
    "required": ["material_ref"], "additionalProperties": False}
RELATION_EVIDENCE = {"type": "object", "properties": {
    **RELATION["properties"], "source_material_ref": REF, "representation_ref": REF,
    "target_material_ref": REF,
    "link_index": {"type": "integer", "minimum": 0}, "quote": QUOTE},
    "required": [*RELATION["required"], "source_material_ref", "representation_ref", "target_material_ref"],
    "additionalProperties": False}
ASSESSMENT = {"type": "object", "properties": {
    "requirement_id": {"type": "string"},
    "status": {"type": "string", "enum": ["addressed", "unresolved", "not_found", "unavailable", "unsupported"]},
    "reason": {"type": "string", "minLength": 1},
    "materials": {"type": "array", "items": MATERIAL},
    "relations": {"type": "array", "items": RELATION_EVIDENCE}},
    "required": ["requirement_id", "status", "reason"], "additionalProperties": False}

ACTIONS = ("coverage", "gap_search")
PROPERTIES = {
    "coverage_id": {"type": "string"},
    "requirements": {"type": "array", "items": REQUIREMENT, "minItems": 1,
                     "description": "Explicit requested material/evidence obligations, not invented research goals. On revision replaces the list."},
    "assessments": {"type": "array", "items": ASSESSMENT,
                    "description": "Updates selected requirements. Source checks do not certify scientific conclusions."},
    "expected_revision": {"type": "integer", "minimum": 0},
    "requirement_ids": {"type": "array", "items": {"type": "string"}, "minItems": 1},
}
DESCRIPTION = (
    "coverage: persist/read explicit material requirements and revise assessments with expected_revision. "
    "Create with question; read with coverage_id; revise with requirements and/or assessments. "
    "Use acquire's exact material_ref/representation_ref, original-source identity, links or byte-located quotes. "
    "An addressed assessment is researcher-reported, not verified research completion. "
    "gap_search: search the network for requirement_ids still unresolved in saved coverage_id, using query "
    "and optional providers/limit. It uses the ordinary durable search queue; discovered links are not acquired evidence."
)


def handle(service, arguments, *, scope, operation_id):
    """scope/operation_id are supplied by the authenticated caller, not copied from arguments."""
    action = arguments["action"]
    coverage_id = arguments.get("coverage_id") or operation_id
    if action == "gap_search":
        return service.prepare_gap_search(coverage_id, arguments["requirement_ids"], arguments["query"],
            scope=scope, search_operation_id=operation_id,
            providers=arguments.get("providers"), limit=arguments.get("limit", 5))
    if action != "coverage":
        raise ValueError("Expected coverage or gap_search")
    if "expected_revision" in arguments:
        return service.revise_coverage(coverage_id, scope=scope, command_id=operation_id,
            expected_revision=arguments["expected_revision"], requirements=arguments.get("requirements"),
            assessments=arguments.get("assessments"))
    if arguments.get("question"):
        return service.prepare_coverage(arguments["question"], scope=scope, operation_id=coverage_id,
                                        requirements=arguments.get("requirements"))
    if "requirements" in arguments or "assessments" in arguments:
        raise ValueError("Revision requires expected_revision")
    return service.get_coverage(coverage_id, scope=scope)


def prepare_inquiry(service, arguments, *, scope, operation_id, task_id):
    """Call before submitting the inquiry Run, including replays; no network or model work."""
    return service.prepare_coverage(arguments["question"], scope=scope, operation_id=operation_id,
                                    requirements=arguments.get("requirements"), task_id=task_id)
