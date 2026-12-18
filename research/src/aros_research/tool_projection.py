from copy import deepcopy


def project(tool, operations, actions=None, *, description=None, selector="action"):
    result = deepcopy(tool)
    schema = result.get("input_schema", {})
    properties = schema.get("properties", {})
    choices = properties.get(selector, {}).get("enum")
    if choices is None:
        return result
    selected = [action for action in choices if actions is None or action in actions]
    definitions = [operations.get(action, {"fields": properties, "required": schema.get("required", [])})
                   for action in selected]
    fields = {selector}.union(*(set(item["fields"]) for item in definitions))
    schema["properties"] = {name: value for name, value in properties.items() if name in fields}
    schema["properties"][selector]["enum"] = selected
    required = set(schema.get("required", []))
    if definitions:
        required |= set.intersection(*(set(item.get("required", [])) for item in definitions))
    schema["required"] = [name for name in schema["properties"] if name in required]
    for name, value in schema["properties"].items():
        applicable = [item for item in definitions if name in item["fields"]]
        keys = set().union(*(item.get("properties", {}).get(name, {}) for item in applicable))
        for key in keys:
            values = [item.get("properties", {}).get(name, {}).get(key, value.get(key)) for item in applicable]
            distinct = []
            for candidate in values:
                if candidate not in distinct:
                    distinct.append(candidate)
            if key == "description":
                value[key] = " ".join(item for item in distinct if item)
            elif key == "enum" and all(isinstance(item, list) for item in values):
                value[key] = []
                for candidate in values:
                    for item in candidate:
                        if item not in value[key]:
                            value[key].append(item)
            elif len(distinct) == 1 and distinct[0] is not None:
                value[key] = deepcopy(distinct[0])
    parts = [description] if description else []
    if any(action not in operations for action in selected):
        parts.append(tool.get("description", ""))
    parts.extend(action + ": " + operations[action]["description"] for action in selected
                 if action in operations and operations[action].get("description"))
    if parts:
        result["description"] = " ".join(dict.fromkeys(part for part in parts if part))
    return result
