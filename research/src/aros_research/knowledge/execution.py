"""Admit Knowledge stages into the application's existing tool environment."""
from copy import deepcopy
from contextlib import contextmanager
from pathlib import PurePosixPath

from ..tool_scope import catalog, restricted
from ..workspace_layout import model_location, model_locations
from ._storage import encoded, normalize_scope


def semantic_owner(knowledge, spec):
    """Resolve reading responsibility from saved stages, including native continuations."""
    domain = spec.get("domain", {})
    if domain.get("kind") != "research_task" or not domain.get("id"):
        return None
    # Domain identity survives a native continuation. A Run name alone does not
    # establish that it is already processing a representation or synthesis.
    row = knowledge.db.execute("""SELECT 'overview' AS kind,o.operation_id,s.stage_id,s.run_task_id AS run_id
        FROM knowledge_overview_stages s JOIN knowledge_overviews o ON o.key=s.task_key
        WHERE s.run_task_id=:owner AND o.scope_json=:scope
        UNION ALL
        SELECT 'synthesis' AS kind,o.operation_id,s.stage_id,s.run_id
        FROM knowledge_synthesis_stages s JOIN knowledge_syntheses o ON o.key=s.task_key
        WHERE s.run_id=:owner AND o.scope_json=:scope LIMIT 1""",
        {"owner": domain["id"], "scope": encoded(normalize_scope(spec["scope"]))}).fetchone()
    return dict(row) if row else None


def configure(knowledge, spec):
    """Only new stages call this; frozen requests retain their original catalog."""
    if knowledge.tool_catalog is not None:
        profile = knowledge.tool_catalog(deepcopy(spec))
        spec["tools"] = deepcopy(profile["tools"])
        spec["external_tools"] = list(profile.get("external_tools", []))
    else:
        spec.setdefault("tools", [])
        spec.setdefault("external_tools", [])
    return spec


@contextmanager
def model_preparation(knowledge, request, cursor):
    if knowledge.model_preparation is None:
        yield request
        return
    with knowledge.model_preparation(request["spec"], cursor) as selection:
        yield {**request, "spec": {**request["spec"], **selection}} if selection else request


def register_reading(knowledge, spec, cursor):
    if knowledge.on_reading_prepared is not None:
        knowledge.on_reading_prepared(spec, cursor)
    elif knowledge.on_run_prepared is not None:
        knowledge.on_run_prepared(spec, "Knowledge")


def task_directory(spec, name):
    base = PurePosixPath("Knowledge/buffer")
    policy = spec.get("write_scope")
    if policy is not None:
        roots = [PurePosixPath(root) for root in policy["roots"]]
        if roots and not any(base.is_relative_to(root) for root in roots):
            source = PurePosixPath(spec.get("working_directory", "."))
            base = (source if any(source.is_relative_to(root) for root in roots) else roots[0]) / "knowledge"
    return str(base / name)


def prepare_workspace(spec, name):
    if not spec.get("tools"):
        return spec
    directory = task_directory(spec, name)
    source = spec.get("working_directory", ".")
    if source == directory:
        return spec
    spec["working_directory"] = directory
    if not restricted(spec, "Knowledge"):
        spec["write_scope"] = {"roots": ["Knowledge"]}
    spec["tools"] = catalog(spec, spec["tools"])
    message = context_message(spec["run_id"], working_context(spec, source_directory=source))
    spec["messages"] = [item for item in spec.get("messages", []) if item.get("message_id") != message["message_id"]]
    spec["messages"].append(message)
    return spec


def working_context(spec, *, source_directory=None):
    if not spec.get("tools"):
        return None
    locations = model_locations(spec.get("working_directory", "."))
    context = {"working_directory": ".", "research_root": locations["research_root"],
               "persistent_work_areas": [locations["knowledge"] + "/buffer", locations["knowledge"] + "/filter"]}
    assignment = ""
    if source_directory is not None:
        context["source_working_directory"] = model_location(source_directory, spec["working_directory"])
        context["knowledge"] = locations["knowledge"]
        context["persistent_work_areas"] = ["."]
        assignment = (
            "Keep this task's notes, scripts and intermediate results in working_directory. "
            "Relative paths quoted in the assignment refer to source_working_directory; read them there. ")
        if not restricted(spec, "Knowledge"):
            assignment += "Use knowledge(save/acquire) to retain reusable materials and organized knowledge. "
        assignment += "Return contribution paths to the assigning researcher.\n"
    return (
        "Use the supplied tools to resolve this task's material questions, inspect originals and correct failed approaches. "
        "Keep original bytes, parsed text, general material representation and task-specific interpretation distinct. "
        "A manifest or opening excerpt is an entry point, not the complete source. "
        "When the requested contribution is ready, return the required result with source references and file locations. "
        "Work stays bounded by this request; it does not initiate unrelated library expansion.\n"
        "These ordinary paths work with file tools, Shell and Python from the current directory. "
        "Knowledge/buffer and Knowledge/filter are persistent work areas, not disposable caches.\n"
        + assignment + encoded(context))


def context_message(run_id, text):
    return {"message_id": run_id + ":working-context", "role": "user", "content": [{"type": "text", "text": text}]}


def observe_tools(knowledge, snapshot, actor="Knowledge"):
    from ..external_tools import can_advance_tools, pending_tools
    if knowledge.on_run_tools is not None and can_advance_tools(snapshot) and pending_tools(snapshot):
        knowledge.on_run_tools(snapshot, actor)
        return knowledge.gateway.get(snapshot["spec"]["run_id"])
    return snapshot
