"""Research reading views; complete immutable captures remain expandable."""
from copy import deepcopy
import json

from aros_research.capture_format import SCHEMA as CAPTURE_SCHEMA, restore
from aros_research.ttcs._runs import encode


SCHEMA = "research-learning-view.v1"


def can_expand(tools):
    for tool in tools:
        if tool.get("name") != "knowledge":
            continue
        schema = tool.get("input_schema", {})
        if "pointer" in schema.get("properties", {}) or schema.get("additionalProperties") is not False:
            return True
    return False


def reading_view(material, *, expandable=True):
    try:
        source = json.loads(material["text"])
    except (ValueError, TypeError):
        return material
    if not isinstance(source, dict) or source.get("schema") not in {"research-step-capture.v1", "research-step-capture.v2", CAPTURE_SCHEMA}:
        return material
    if not expandable:
        original = restore(source)
        return material if original is source else {**material, "text": encode(original)}
    step, session = source.get("step"), source.get("session_snapshot")
    if not isinstance(step, dict) or not isinstance(session, dict):
        return material
    expanded = [{"pointer": "/step/checkpoint", "purpose": "Original Step context and environment"}]
    runs = []
    for index, run in enumerate(session.get("runs", [])):
        if not isinstance(run, dict):
            return material
        pointer = f"/session_snapshot/runs/{index}"
        runs.append({**{key: value for key, value in run.items() if key not in {"spec", "snapshot"}},
                     "source_pointer": pointer})
        expanded.append({"pointer": pointer, "purpose": "Complete native model/tool record", "run_id": run.get("id")})
    view = {**{key: value for key, value in source.items() if key not in {"schema", "step", "session_snapshot", "encoding"}},
            "schema": SCHEMA, "source_schema": source["schema"],
            "step": {key: value for key, value in step.items() if key != "checkpoint"},
            "session_snapshot": {**{key: value for key, value in session.items() if key != "runs"}, "runs": runs},
            "expand": expanded}
    return {**material, "text": encode(view), "view": SCHEMA,
            "source_bytes": len(material["text"].encode("utf-8"))}


def prepare(context, tools):
    """Select authored research records without re-injecting prior model inputs."""
    expandable = can_expand(tools)
    selected = deepcopy(context)
    selected["source_materials"] = [reading_view(item, expandable=expandable) for item in context["source_materials"]]
    if not expandable:
        return selected
    selected["source_reading"] = (
        "Research learning views retain the full Meta-Trace, goals, human dialogue and results. "
        "Prior input checkpoints and native Run records remain in each original ref. "
        "Use knowledge(action=read, ref=the exact origin/object_id/version_id, pointer=an expand pointer) "
        "to inspect their evidence, tool results or reasoning when needed; offset/limit page the selected field. "
        "Reading a view does not mean every original tool record has been examined."
    )
    return selected
