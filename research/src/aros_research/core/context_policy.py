"""Session working-context choices, separate from provider capacity and budget."""
from copy import deepcopy
import json

from ..context.capacity import input_limit
from ..context.capacity import initial_input_limit as initial_limit
from .store import encode, identity

DEFAULT = {"target_input_tokens": 300_000}
UNSET = object()


def initial_input_limit(model, context_policy, *, actor):
    """Leave working space after a fresh Main's selected research history."""
    if actor == "SessionSpirit":
        from aros_research.spirit.finalization import policy
        finalization = policy(actor, "spirit")
    else:
        from .finalization import policy
        finalization = policy()
    return initial_limit(model, context_policy, finalization)


def validate(policy):
    if policy is not None and (not isinstance(policy, dict)
            or set(policy) != {"target_input_tokens"}
            or type(policy["target_input_tokens"]) is not int
            or policy["target_input_tokens"] <= 0):
        raise ValueError("context_policy must be null or a positive target_input_tokens")
    return deepcopy(policy)


def working_target(model):
    """Default for new contexts. Preserve configured limits and provider capacity separately."""
    return DEFAULT.copy()


def configuration(service, session_id, *, model=None):
    session = service.store.require("research_sessions", session_id)
    row = service.store.one("SELECT policy,revision FROM research_context_policies WHERE session_id=:session",
                            {"session": session_id})
    return {"session_id": session_id, "revision": row["revision"] if row else 0,
            "context_policy": json.loads(row["policy"]) if row else working_target(
                model if model is not None else (json.loads(session["model"]) or {}))}


def configure(service, session_id, *, context_policy, apply_to_running=False,
              expected_revision=None, command_id=None):
    policy = validate(context_policy)
    if type(apply_to_running) is not bool:
        raise ValueError("apply_to_running must be boolean")
    command_id = command_id or identity("context_policy")
    request = dict(session_id=session_id, context_policy=policy,
                   apply_to_running=apply_to_running, expected_revision=expected_revision)
    with service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "configure_context_policy", request)
        if saved:
            return saved
        previous = configuration(service, session_id)
        if expected_revision is not None and previous["revision"] != expected_revision:
            raise ValueError("Working-context choice changed since it was read")
        revision = previous["revision"] + 1
        service.db.execute("""INSERT INTO research_context_policies(session_id,policy,revision)
            VALUES(:session,:policy,:revision) ON CONFLICT(session_id) DO UPDATE
            SET policy=excluded.policy,revision=excluded.revision""",
            {"session": session_id, "policy": encode(policy), "revision": revision})
        updated = []
        if apply_to_running:
            for run in service.store.all("""SELECT id FROM research_runs WHERE session_id=:session
                AND kind IN ('core','spirit','dialogue','branch') AND consumed=0
                AND status NOT IN ('completed','failed','cancelled')""", {"session": session_id}):
                service.store.enqueue(session_id, run["id"], "context_policy",
                    {"context_policy": policy}, f"{command_id}:{run['id']}")
                updated.append(run["id"])
        result = {"session_id": session_id, "revision": revision,
                  "context_policy": policy, "updated_runs": updated}
        service.store.event(session_id, "context_policy_updated", result)
        service.store.remember(command_id, "configure_context_policy", request, result)
    return result
