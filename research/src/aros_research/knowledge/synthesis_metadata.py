"""Read only the overview identity needed by parsed-source synthesis."""
from copy import deepcopy

from .overview_identity import fields


def overview(knowledge, request, ref):
    """Return (object, selection record); callers still use check_overview.

    The v2 projection is not a full overview or evidence of source coverage.
    Missing publication metadata and v1 consumers retain the full record path.
    """
    from .synthesis_sources import read, record

    if request.get("version", 1) < 2:
        return record(knowledge, request, ref)
    obj = read(knowledge, request, ref, limit=1)["object"]
    metadata = obj.get("metadata", {})
    required = ("material_ref", "representation_ref", "context_key", "generation_version")
    if (obj.get("kind") != "material_overview" or not all(name in metadata for name in required)
            or metadata["generation_version"] != 2):
        return record(knowledge, request, ref)
    # Overview._publish writes these exact values into both body and metadata.
    return obj, {"schema": "aros.knowledge-overview", "schema_version": metadata["generation_version"],
                 "source": {name: deepcopy(metadata[name]) for name in ("material_ref", "representation_ref")},
                 "context_key": metadata["context_key"], **fields(metadata)}
