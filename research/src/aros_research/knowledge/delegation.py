"""Knowledge inquiry inputs from the owning research and caller's material."""
from copy import deepcopy
import json
from pathlib import Path
from ..context.contribution import closing_policy


def backend_tools(tools):
    """Restore Knowledge's internal tools from the Main delegation interface."""
    from ..tools import KNOWLEDGE_TOOL
    result = deepcopy(tools)
    for index, tool in enumerate(result):
        properties = tool.get("input_schema", {}).get("properties", {})
        if tool["name"] == "knowledge" and "request" in properties and "action" not in properties:
            result[index] = deepcopy(KNOWLEDGE_TOOL)
    return result


def worker_tools(tools):
    from .operations import project_tool
    excluded = {"investigate", "interpret", "continue", "input", "pause", "resume", "cancel", "coverage", "gap_search"}
    return [project_tool(tool, actions=[action for action in tool.get("input_schema", {}).get("properties", {})
                .get("action", {}).get("enum", []) if action not in excluded])
            if tool["name"] == "knowledge" else tool for tool in backend_tools(tools)]


def run_policy(parent, model):
    """Keep the caller's working window and Knowledge's contribution boundary."""
    from ..core.context_policy import DEFAULT
    return {"context_policy": deepcopy(parent.get("context_policy", DEFAULT)),
            "finalization": closing_policy(model)}


def messages(research, spec, arguments, key):
    domain = spec["domain"]
    context = {"question": arguments["question"]}
    if arguments.get("sources"):
        context["sources"] = deepcopy(arguments["sources"])
    if arguments["action"] == "investigate" and arguments.get("materials"):
        context["materials"] = deepcopy(arguments["materials"])
    if arguments.get("requirements"):
        context["material_requirements"] = deepcopy(arguments["requirements"])
    session_id = domain.get("session_id")
    if session_id:
        session = research.store.one("""SELECT s.original_goal,s.goal_revision,s.mode,g.goal
            FROM research_sessions s JOIN research_goals g
              ON g.session_id=s.id AND g.revision=s.goal_revision WHERE s.id=:session_id""", {"session_id": session_id})
        if session is None:
            raise KeyError(session_id)
        context["research"] = dict(session)
        if arguments["action"] in {"investigate", "interpret"} and session["original_goal"] == session["goal"]:
            context["research"].pop("original_goal")
        if domain.get("step_id"):
            step = research.store.one("""SELECT ordinal,role,phase,checkpoint
                FROM research_steps WHERE id=:step_id AND session_id=:session_id""",
                {"step_id": domain["step_id"], "session_id": session_id})
            if step is None:
                raise KeyError(domain["step_id"])
            checkpoint = json.loads(step["checkpoint"])
            context["step"] = {name: step[name] for name in ("ordinal", "role", "phase")}
            context["step"]["mode"] = checkpoint.get("mode", session["mode"])
    instructions = Path(__file__).with_name("research.md").read_text(encoding="utf-8")
    if arguments["action"] == "investigate":
        instructions += "\n" + Path(__file__).with_name("organization.md").read_text(encoding="utf-8")
    return [
        {"message_id": key + ":role", "role": "system", "content": [{"type": "text",
            "text": instructions}]},
        {"message_id": key + ":question", "role": "user", "content": [
            {"type": "text", "text": json.dumps(context, ensure_ascii=False)},
            *deepcopy(arguments.get("context", [])),
        ]},
    ]


def _excludes_images(model):
    """Match Harness input projection; unknown capabilities remain eligible."""
    capabilities = model.get("capabilities") or {}
    modalities = capabilities.get("input_modalities")
    return ("image" in (capabilities.get("unsupported_input_modalities") or ())
            or (modalities is not None and "image" not in modalities))


def inquiry(research, spec, arguments, key, native, model_for):
    actor = "Knowledge"
    visual = arguments["action"] == "interpret"
    if visual:
        if not arguments.get("sources") and not arguments.get("context"):
            raise ValueError("Visual interpretation needs source paths/pages or native image context")
    model, fallbacks = deepcopy(model_for(spec, actor))
    if visual and _excludes_images(model):
        raise ValueError("The selected Knowledge model does not support image input. Read available text or select an image-capable Knowledge model.")
    inputs = messages(research, spec, arguments, key)
    if visual:
        inputs[0]["content"][0]["text"] += "\n\n" + Path(__file__).with_name("vision.md").read_text(encoding="utf-8")
    native = worker_tools(native)
    child = {
        "run_id": "knowledge:" + key, "scope": spec["scope"],
        "domain": {**spec["domain"], "kind": "research_task", "id": "knowledge:" + key},
        "workspace_root": spec["workspace_root"], "model": model, "fallback_models": fallbacks,
        "working_directory": spec.get("working_directory", "."),
        "budget": deepcopy(spec.get("budget", {})), "tools": native,
        **run_policy(spec, model),
        "external_tools": [tool["name"] for tool in native if tool["name"] in spec.get("external_tools", [])],
        "messages": inputs,
    }
    if spec.get("budget_group_id"):
        child["budget_group_id"] = spec["budget_group_id"]
    if "write_scope" in spec:
        child["write_scope"] = deepcopy(spec["write_scope"])
    if "execution_target" in spec:
        child["execution_target"] = deepcopy(spec["execution_target"])
    from .execution import context_message, working_context
    work = working_context(child)
    if work:
        child["messages"].append(context_message(child["run_id"], work))
    return actor, child
