"""Short, read-only citation actions over the bibliography owner."""
from .library_tools import REF


ACTIONS = {"cite", "citation_styles"}
PROPERTIES = {
    "document_ref": {**REF, "description": "For cite: exact note/topic version; renders its complete Markdown, not a read page."},
    "citations": {"type": "object", "properties": {
        "style": {"type": "string", "minLength": 1},
        "locale": {"type": "string", "minLength": 1},
        "bindings": {"type": "array", "items": {"type": "object", "properties": {
            "key": {"type": "string", "minLength": 1}, "ref": REF},
            "required": ["key", "ref"], "additionalProperties": False}}},
        "required": ["style", "bindings"], "additionalProperties": False,
        "description": "For save/cite: CSL style, optional locale (default en-US), and exact reference bindings. Keys contain no whitespace or [];,@. Omit to retain document settings; an explicit settings object replaces them."},
}


def handle(knowledge, arguments, *, scope, reference_scope=None):
    from .bibliography import KnowledgeBibliography
    owner = KnowledgeBibliography(knowledge)
    if arguments["action"] == "citation_styles":
        return owner.styles()
    return owner.render(scope=scope, reference_scope=reference_scope,
        request={key: arguments[key] for key in ("document_ref", "text", "citations") if key in arguments})
