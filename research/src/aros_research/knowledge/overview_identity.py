"""Optional neutral identity from existing reading outputs, never a source edit."""
from copy import deepcopy

from .layout import _type


FIELDS = ("material_identity", "material_identity_error")


def fields(value):
    return {name: deepcopy(value[name]) for name in FIELDS if name in value}


def decode(value):
    identity = value.get("material_identity")
    if identity is None:
        return {}
    try:
        if not isinstance(identity, dict) or set(identity) - {"title", "material_type", "tags"}:
            raise ValueError("material_identity accepts optional title, material_type and tags")
        result = {}
        for name in ("title", "material_type"):
            if name not in identity or identity[name] is None:
                continue
            if not isinstance(identity[name], str) or not identity[name].strip():
                raise ValueError(name + " must be nonempty text when supplied")
            result[name] = identity[name].strip()
        if "material_type" in result:
            result["material_type"] = result["material_type"].casefold().replace("_", "-").replace(" ", "-")
            if _type(result["material_type"]) is None:
                raise ValueError("material_type must use an existing Knowledge type")
        if "tags" in identity and identity["tags"] is not None:
            tags = identity["tags"]
            if not isinstance(tags, list) or any(not isinstance(tag, str) or not tag.strip() for tag in tags):
                raise ValueError("tags must be a list of nonempty strings")
            result["tags"] = list(dict.fromkeys(tag.strip() for tag in tags))
        return {"material_identity": result} if result else {}
    except ValueError as error:
        # Optional classification must not discard a valid material reading or
        # schedule another model call. The native output retains rejected data.
        return {"material_identity_error": {"code": "invalid_material_identity", "message": str(error)}}
