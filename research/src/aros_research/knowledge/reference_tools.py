"""Save citable references through the existing bibliography owner."""
from .library_tools import REF


PROPERTIES = {
    "csl": {"type": "object", "description": "For reference: CSL-JSON bibliographic data with type and title; include known authors, date and identifiers. Omit unknown fields."},
    "attachments": {"type": "array", "items": REF,
                    "description": "For reference: exact retained source versions attached to this reference. Omit to retain attachments when editing; [] clears them."},
}


def handle(knowledge, arguments, *, scope, command_id, reference_scope=None):
    from .bibliography import KnowledgeBibliography
    if "csl" not in arguments:
        raise ValueError("reference saves bibliography metadata and requires csl. "
                         "Use find to browse sources or read with ref to inspect one.")
    return KnowledgeBibliography(knowledge).save(scope=scope, command_id=command_id,
        reference_scope=reference_scope,
        **{name: arguments[name] for name in ("csl", "attachments", "base_ref") if name in arguments})
