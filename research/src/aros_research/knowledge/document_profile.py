"""Typed document fields stored in the document's versioned metadata."""
import json
import math


def exact_ref(value):
    return (isinstance(value, dict) and set(value) == {"origin", "object_id", "version_id"}
            and all(isinstance(item, str) and item for item in value.values()))


def normalize(value):
    if not isinstance(value, dict) or value.keys() - {"aliases", "summary", "properties"}:
        raise ValueError("Document profile requires aliases, summary and properties")
    aliases, summary, properties = value.get("aliases", []), value.get("summary", ""), value.get("properties", [])
    if not isinstance(aliases, list) or any(not isinstance(alias, str) for alias in aliases):
        raise ValueError("Document aliases must be strings")
    if not isinstance(summary, str) or not isinstance(properties, list):
        raise ValueError("Document profile requires a text summary and a property list")
    normalized = []
    for item in properties:
        if (not isinstance(item, dict) or item.keys() - {"name", "value", "unit", "conditions", "sources"}
                or not isinstance(item.get("name"), str) or not item["name"].strip() or "value" not in item):
            raise ValueError("Document properties require a name and value")
        entry, literal = dict(item), item["value"]
        if not (literal is None or isinstance(literal, (str, bool, int))
                or isinstance(literal, float) and math.isfinite(literal) or exact_ref(literal)):
            raise ValueError("A document property value must be a JSON primitive or an exact Knowledge reference")
        if "unit" in item and not isinstance(item["unit"], str):
            raise ValueError("A document property unit must be text")
        if "conditions" in item and (not isinstance(item["conditions"], dict)
                                      or "document_property" in item["conditions"]):
            raise ValueError("Property conditions must be an object; document_property identifies its saved relation")
        if "sources" in item and (not isinstance(item["sources"], list)
                                   or any(not exact_ref(ref) for ref in item["sources"])):
            raise ValueError("Document property sources must be exact Knowledge references")
        normalized.append(entry)
    result = {"aliases": list(dict.fromkeys(alias.strip() for alias in aliases if alias.strip())),
              "summary": summary, "properties": normalized}
    try:
        json.dumps(result, allow_nan=False)
    except (TypeError, ValueError) as error:
        raise ValueError("Document profile must contain JSON values") from error
    return result


def read(metadata):
    return normalize(metadata.get("document_profile", {}))


def incoming_metadata(request, base=None):
    """Keep an omitted profile while metadata retains its existing merge semantics."""
    if "metadata" not in request and "profile" not in request:
        return None
    before = base or {}
    metadata = dict(request.get("metadata", before))
    if "profile" in request:
        profile = normalize(request["profile"])
        if "document_profile" in metadata and "metadata" in request:
            supplied = normalize(metadata["document_profile"])
            if supplied != profile and supplied != read(before):
                raise ValueError("Supply one document profile through profile or metadata.document_profile")
        metadata["document_profile"] = profile
    elif "document_profile" in metadata:
        metadata["document_profile"] = normalize(metadata["document_profile"])
    elif "document_profile" in before:
        metadata["document_profile"] = before["document_profile"]
    return metadata


def authored_relations(existing):
    return [item for item in existing if not isinstance(item.get("conditions", {}).get("document_property"), dict)]


def relations(profile, existing):
    """Project reference-valued statements into the existing Universe graph."""
    result = authored_relations(existing)
    for ordinal, item in enumerate(profile["properties"]):
        if not exact_ref(item["value"]):
            continue
        statement = {"ordinal": ordinal, "name": item["name"]}
        if "unit" in item:
            statement["unit"] = item["unit"]
        result.append({"predicate": item["name"], "target": item["value"],
                       "conditions": {**item.get("conditions", {}), "document_property": statement},
                       "sources": item.get("sources", [])})
    return result
