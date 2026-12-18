"""Session model choices; the Harness owns route availability and recovery."""
from copy import deepcopy
from contextlib import contextmanager
import json

from aros_research.storage.sql import json_bool, json_text
from .store import encode, identity, now
from .modes import MODES

CORE_ACTORS = {"Agent1", "Agent2", "Agent3", "Agent4"}
MODEL_OWNERS = {"Knowledge/Vision": "Knowledge", "Memory/Spirit": "SessionSpirit",
                "TTCS/Integrator": "TTCS/Generator"}

ACTORS = {"default", "Agent1", "Agent2", "Agent3", "Agent4", "SessionSpirit",
          "TTCS/Generator", "TTCS/Verifier", "TTCS/Reviewer", "Knowledge", "Memory/Navigator", "Explanation",
          "Memory/Progress", "Copilot"}


def initialize(db):
    from aros_research.database import migrate
    migrate(db, "research_0001")


def configuration(service, session_id):
    session = service.store.require("research_sessions", session_id)
    rows = service.store.all("SELECT * FROM research_role_models WHERE session_id=:session", {"session": session_id})
    choices = {row["actor"]: {**json.loads(row["config"]), "revision": row["revision"]}
               for row in rows if row["actor"] not in MODEL_OWNERS}
    default = {"fallback_models": [], "revision": 0, **choices.pop("default", {}), "model": json.loads(session["model"])}
    modes = {}
    for actor, choice in choices.items():
        for mode, selected in choice.pop("modes", {}).items():
            modes.setdefault(mode, {})[actor] = selected
    result = {"session_id": session_id, "default": default, "roles": choices}
    defaults_revision = default.pop("defaults_revision", None)
    if defaults_revision is not None:
        result["defaults_revision"] = defaults_revision
    for actor, choice in choices.items():
        if choice.get("inherit"):
            source = choices.get(_role_source(result, actor), default)
            choices[actor] = {"model": deepcopy(source["model"]),
                              "fallback_models": deepcopy(source.get("fallback_models", [])),
                              "revision": choice["revision"], "inherit": True}
    for actors in modes.values():
        for actor, choice in actors.items():
            if choice.get("inherit"):
                source = choices.get(_role_source(result, actor), default)
                actors[actor] = {**deepcopy(source), "revision": choice["revision"], "inherit": True}
    if modes:
        result["modes"] = modes
    return result


def selection(choices, actor, mode=None):
    choice = choices.get("modes", {}).get(mode, {}).get(actor)
    if actor in CORE_ACTORS and choice and not choice.get("inherit"):
        return choice
    return choices["roles"].get(_role_source(choices, actor), choices["default"])


def resolve(service, session_id, actor, *, mode=None):
    choices = configuration(service, session_id)
    selected = selection(choices, actor, mode)
    return deepcopy(selected["model"]), deepcopy(selected.get("fallback_models", []))


def deferred_selection(service, session_id, actor, after):
    change = _deferred_change(service, session_id, actor, after)
    return change["selection"] if change else None


def _deferred_change(service, session_id, actor, after):
    if after is None or not session_id:
        return None
    actor = MODEL_OWNERS.get(actor, actor)
    dialect = service.db.dialect
    field = lambda *path: json_text(dialect, "e.data", *path)
    values = {"session": session_id, "actor": actor, "after": after}
    if dialect == "postgresql":
        effective = "(CAST(c.result AS JSONB)->'roles'->:actor)"
        inherited = f"CAST({effective}->>'inherit' AS BOOLEAN)"
    else:
        effective = "json_extract(c.result,:role_path)"
        inherited = "(json_extract(c.result,:inherit_path) <> 0)"
        values.update(role_path="$.roles." + json.dumps(actor),
                      inherit_path="$.roles." + json.dumps(actor) + ".inherit")
    row = service.store.one(f"""SELECT c.id,c.result FROM research_events e
        JOIN research_commands c ON c.id={field('command_id')}
        WHERE e.session_id=:session AND e.kind='models_updated' AND e.seq>:after
          AND {json_bool(dialect, 'e.data', 'apply_to_waiting')}
          AND {field('mode')} IS NULL
          AND ({field('actor')}=:actor OR ({field('actor')}='default'
            AND (c.operation='apply_model_defaults' OR {effective} IS NULL OR {inherited})))
        ORDER BY e.seq DESC LIMIT 1""", values)
    if row is None:
        return None
    selected = selection(json.loads(row["result"]), actor)
    return {"command_id": row["id"], "selection": {"model": deepcopy(selected["model"]),
            "fallback_models": deepcopy(selected.get("fallback_models", []))}}


def delegated_selection(service, kind, task_id, actor):
    task = json_text(service.db.dialect, "data", "task_id")
    owner = json_text(service.db.dialect, "data", "kind")
    row = service.store.one(f"""SELECT e.session_id,e.seq FROM research_support_work w
        JOIN research_events e ON e.session_id=w.session_id AND e.kind='support_assigned'
        WHERE w.kind=:kind AND w.task_id=:task AND {task}=:task AND {owner}=:kind
        ORDER BY e.seq LIMIT 1""", {"kind": kind, "task": task_id})
    return deferred_selection(service, row["session_id"], actor, row["seq"]) if row else None


@contextmanager
def coordinate_update(service, session_id, *, command_id, apply_to_waiting, actor=None, mode=None):
    from aros_research.loop_work import coordinate

    with coordinate(service, session_id):
        if (apply_to_waiting and actor in {None, "default", "Knowledge"} and mode is None
                and service.bind_deferred_models is not None
                and service.store.one("SELECT id FROM research_commands WHERE id=:id", {"id": command_id}) is None):
            service.bind_deferred_models(session_id, service.store.event_cursor(session_id))
        yield


@contextmanager
def deferred_preparation(service, spec, cursor, *, actor="Knowledge"):
    from aros_research.loop_work import coordinate

    session_id = spec["domain"].get("session_id")
    if session_id is None:
        yield None
        return
    with coordinate(service, session_id):
        yield deferred_selection(service, session_id, actor, cursor())


def register_deferred(service, spec, cursor, *, actor="Knowledge"):
    from .dispatch import register_related_run, related_run_registered
    from aros_research.loop_work import coordinate

    session_id = spec["domain"].get("session_id")
    if session_id is None:
        return
    if related_run_registered(service, spec) and _deferred_model_request(service, spec, actor, cursor()) is None:
        return
    with coordinate(service, session_id):
        register_related_run(service, spec, actor)
        request = _deferred_model_request(service, spec, actor, cursor())
        if request is None:
            return
        command_id, selection = request
        with service.store.transaction(session_id):
            if service.store.one("SELECT command_id FROM research_outbox WHERE command_id=:id", {"id": command_id}) is None:
                service.store.enqueue(session_id, spec["run_id"], "model", selection, command_id)


def _deferred_model_request(service, spec, actor, after):
    change = _deferred_change(service, spec["domain"].get("session_id"), actor, after)
    if change is None:
        return None
    run = service.store.one("SELECT consumed,status,snapshot FROM research_runs WHERE id=:id", {"id": spec["run_id"]})
    if run is None:
        raise KeyError(spec["run_id"])
    if run["consumed"] or run["status"] in {"completed", "failed", "cancelled"}:
        return None
    current = json.loads(run["snapshot"])["spec"] if run["snapshot"] else spec
    if same_choice(current.get("model"), current.get("fallback_models", []), change["selection"]):
        return None
    command_id = f"{change['command_id']}:{spec['run_id']}"
    if service.store.one("SELECT command_id FROM research_outbox WHERE command_id=:id", {"id": command_id}) is not None:
        return None
    return command_id, change["selection"]


def same_choice(model, fallbacks, requested):
    def normalized(value):
        return {"provider": "openai_compatible", "extra_body": {}, "provider_options": {}, **value}
    return (model is not None and normalized(model) == normalized(requested["model"])
            and [normalized(item) for item in fallbacks]
            == [normalized(item) for item in requested.get("fallback_models", [])])


def _role_source(choices, actor):
    actor = MODEL_OWNERS.get(actor, actor)
    if actor in choices["roles"] and not choices["roles"][actor].get("inherit"):
        return actor
    return "default"


def _run_actor(service, run):
    if run["actor"] != "ContextOrganizer":
        return run["actor"]
    domain_id = json_text(service.db.dialect, "control_data", "spec", "domain", "id")
    owner = service.store.one(f"SELECT {domain_id} AS domain_id FROM research_runs WHERE id=:id", {"id": run["id"]})
    job_id = owner["domain_id"].removeprefix("continuation:")
    job = service.store.one("SELECT run_id,submission FROM research_context_requests WHERE id=:id",
                            {"id": job_id})
    if job is None:
        return None
    submission = json.loads(job["submission"])
    if "model_actor" in submission:
        return submission["model_actor"]
    # Older jobs retain the original explicit-model choice in their command.
    result_job = json_text(service.db.dialect, "result", "job_id")
    command = service.store.one(f"SELECT request FROM research_commands WHERE operation='context_request' AND {result_job}=:job",
                                {"job": job_id})
    if command is None or json.loads(command["request"]).get("model") is not None:
        return None
    source = service.store.require("research_runs", job["run_id"])
    return source["actor"] if source["kind"] == "auxiliary" else "SessionSpirit"


def validate_model(model):
    if not isinstance(model, dict) or not all(isinstance(model.get(key), str) and model[key].strip() for key in ("base_url", "model")):
        raise ValueError("Each model needs its actual base_url and model identifier")
    if "context_window" in model and (type(model["context_window"]) is not int or model["context_window"] <= 0):
        raise ValueError("context_window must be a positive token capacity when known")


def _choice_value(actor, model, fallback_models, *, mode=None):
    if actor in MODEL_OWNERS:
        owner = MODEL_OWNERS[actor]
        raise ValueError(f"{actor} uses {owner}'s model; configure {owner} instead")
    if actor not in ACTORS:
        raise ValueError("Unknown research model role")
    if mode is not None and (mode not in MODES or actor not in CORE_ACTORS):
        raise ValueError("Mode-specific models apply to Agent1–Agent4 in discovery, coding or writing")
    if model is None:
        if actor == "default":
            raise ValueError(f"{actor} requires an explicit model choice")
        if fallback_models:
            raise ValueError("Inherited roles use their source's fallback models")
    else:
        validate_model(model)
    if not isinstance(fallback_models, (list, tuple)):
        raise ValueError("fallback_models is an ordered array of selected model configurations")
    for fallback in fallback_models:
        validate_model(fallback)
    if model is None:
        return {"inherit": True}
    value = {"fallback_models": list(fallback_models)}
    if actor != "default":
        value["model"] = model
    return value


def _initial_choice(actor, choice, *, mode=None):
    if (actor == "default" or not isinstance(choice, dict) or "model" not in choice
            or choice["model"] is None or choice.keys() - {"model", "fallback_models"}):
        raise ValueError("Initial role choices need a model and optional fallback_models; omit inherited choices")
    return _choice_value(actor, choice["model"], choice.get("fallback_models", []), mode=mode)


def initial_values(models):
    if not isinstance(models, dict) or models.keys() - {"fallback_models", "roles", "modes"}:
        raise ValueError("Initial models contain fallback_models, roles and modes")
    roles, modes = models.get("roles", {}), models.get("modes", {})
    if not isinstance(roles, dict) or not isinstance(modes, dict):
        raise ValueError("Initial roles and modes must be model-choice maps")
    values = {}
    if "fallback_models" in models:
        fallbacks = models["fallback_models"]
        if not isinstance(fallbacks, (list, tuple)):
            raise ValueError("fallback_models is an ordered array of selected model configurations")
        for fallback in fallbacks:
            validate_model(fallback)
        values["default"] = {"fallback_models": list(fallbacks)}
    for actor, choice in roles.items():
        values[actor] = _initial_choice(actor, choice)
    for mode, choices in modes.items():
        if mode not in MODES or not isinstance(choices, dict):
            raise ValueError("Mode-specific models apply to Agent1-4 in discovery, coding or writing")
        for actor, choice in choices.items():
            selected = _initial_choice(actor, choice, mode=mode)
            values.setdefault(actor, {"inherit": True}).setdefault("modes", {})[mode] = {**selected, "revision": 1}
    return values


def initialize_choices(service, session_id, model, models, *, defaults_revision=None):
    values = initial_values(models)
    if "fallback_models" in models:
        validate_model(model)
    if defaults_revision is not None:
        values.setdefault("default", {"fallback_models": []})["defaults_revision"] = defaults_revision
    updated = now()
    for actor, value in values.items():
        service.db.execute("""INSERT INTO research_role_models(session_id,actor,config,revision,updated_at)
            VALUES(:session,:actor,:config,:revision,:updated)""",
            {"session": session_id, "actor": actor, "config": encode(value),
             "revision": 0 if value.get("inherit") else 1, "updated": updated})


def enqueue_updates(service, session_id, before, after, command_id, *, actor=None, mode=None):
    step_mode = f"CASE WHEN r.kind IN ('core','branch') THEN {json_text(service.db.dialect, 's.checkpoint', 'mode')} END"
    updated = []
    for run in service.store.all(f"""SELECT r.id,r.actor,r.status,{step_mode} AS mode
            FROM research_runs r LEFT JOIN research_steps s ON s.id=r.step_id
            WHERE r.session_id=:session AND r.consumed=0
            AND r.status IN ('pending_create','ready','running','waiting','paused')""", {"session": session_id}):
        run_actor = _run_actor(service, run)
        if run_actor is None:
            continue
        run_actor = MODEL_OWNERS.get(run_actor, run_actor)
        if actor is not None:
            if mode:
                if run_actor != actor or run["mode"] != mode:
                    continue
            else:
                override = after.get("modes", {}).get(run["mode"], {}).get(run_actor)
                if override and not override.get("inherit"):
                    continue
                if actor not in {run_actor, _role_source(before, run_actor), _role_source(after, run_actor)}:
                    continue
        selected = selection(after, run_actor, run["mode"])
        payload = {"model": selected["model"], "fallback_models": selected.get("fallback_models", [])}
        service.store.enqueue(session_id, run["id"], "model", payload, f"{command_id}:{run['id']}")
        updated.append(run["id"])
    if mode is None:
        from aros_research.observers.models import enqueue_selection
        updated.extend(enqueue_selection(service, session_id, actor or "Copilot", before, after, command_id))
    return updated


def configure(service, session_id, *, model, actor="default", mode=None, fallback_models=(),
              apply_to_waiting=True, expected_revision=None, command_id=None):
    value = _choice_value(actor, model, fallback_models, mode=mode)
    command_id = command_id or identity("models")
    request = {"session_id": session_id, "actor": actor, "model": model, "fallback_models": list(fallback_models),
               "apply_to_waiting": apply_to_waiting, "expected_revision": expected_revision}
    if mode is not None:
        request["mode"] = mode
    with coordinate_update(service, session_id, command_id=command_id, apply_to_waiting=apply_to_waiting,
                           actor=actor, mode=mode), service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "configure_models", request)
        if saved:
            return saved
        choices = configuration(service, session_id)
        base = choices["default"] if actor == "default" else choices["roles"].get(actor, {"revision": 0})
        previous = choices.get("modes", {}).get(mode, {}).get(actor, {"revision": 0}) if mode else base
        if expected_revision is not None and previous["revision"] != expected_revision:
            raise ValueError("Model choice was changed by another request")
        if actor == "default":
            service.db.execute("UPDATE research_sessions SET model=:model WHERE id=:id", {"model": encode(model), "id": session_id})
        row = service.store.one("SELECT config FROM research_role_models WHERE session_id=:session AND actor=:actor",
                                {"session": session_id, "actor": actor})
        stored = json.loads(row["config"]) if row else {"inherit": True}
        if mode:
            stored.setdefault("modes", {})[mode] = {**value, "revision": previous["revision"] + 1}
            value = stored
        elif stored.get("modes"):
            value["modes"] = stored["modes"]
        if actor == "default" and "defaults_revision" in stored:
            value["defaults_revision"] = stored["defaults_revision"]
        service.db.execute("""INSERT INTO research_role_models(session_id,actor,config,revision,updated_at)
            VALUES(:session,:actor,:config,:revision,:updated)
            ON CONFLICT(session_id,actor) DO UPDATE SET config=excluded.config,revision=excluded.revision,updated_at=excluded.updated_at""",
            {"session": session_id, "actor": actor, "config": encode(value),
             "revision": base["revision"] + (mode is None), "updated": now()})
        effective = configuration(service, session_id)
        updated = []
        if apply_to_waiting:
            updated = enqueue_updates(service, session_id, choices, effective, command_id, actor=actor, mode=mode)
        result = {**effective, "updated_runs": updated}
        service.store.event(session_id, "models_updated", {"actor": actor, "revision": previous["revision"] + 1,
            "updated_runs": updated, "apply_to_waiting": apply_to_waiting, "command_id": command_id,
            **({"mode": mode} if mode else {})})
        service.store.remember(command_id, "configure_models", request, result)
    return result
