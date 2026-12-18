from copy import deepcopy
import json

from aros_protocol import ModelConfig
from aros_research.ttcs import Conflict
from . import models
from .store import encode, now


def _user(user_id):
    if not isinstance(user_id, str) or not user_id.strip():
        raise ValueError("user_id is required for model defaults")
    return user_id


def read(service, user_id):
    user_id = _user(user_id)
    row = service.store.one("SELECT revision,config FROM research_user_models WHERE user_id=:user",
                            {"user": user_id})
    config = json.loads(row["config"]) if row else {"model": None, "models": {}}
    return {"user_id": user_id, "revision": row["revision"] if row else 0, **config}


def configure(service, *, user_id, model, models: dict, expected_revision, command_id):
    user_id = _user(user_id)
    if type(expected_revision) is not int or expected_revision < 0:
        raise ValueError("expected_revision must be a nonnegative integer")
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("command_id is required")
    from .models import initial_values, validate_model
    values = initial_values(models)
    selected = [model] if model is not None else []
    for value in values.values():
        if "model" in value:
            selected.append(value["model"])
        selected.extend(value.get("fallback_models", []))
        for choice in value.get("modes", {}).values():
            selected.append(choice["model"])
            selected.extend(choice.get("fallback_models", []))
    for choice in selected:
        validate_model(choice)
        if choice.keys() - ModelConfig.__annotations__.keys():
            raise ValueError("Use ModelConfig fields and credential references")
    request = {"user_id": user_id, "model": model, "models": models, "expected_revision": expected_revision}
    with service.store.transaction(owner=("user_models", user_id), command_id=command_id):
        saved = service.store.replay(command_id, "configure_model_defaults", request)
        if saved:
            return saved
        if read(service, user_id)["revision"] != expected_revision:
            raise Conflict("User model defaults were changed by another request")
        revision = expected_revision + 1
        service.db.execute("""INSERT INTO research_user_models(user_id,revision,config)
            VALUES(:user,:revision,:config) ON CONFLICT(user_id) DO UPDATE SET
            revision=excluded.revision,config=excluded.config""",
            {"user": user_id, "revision": revision, "config": encode({"model": model, "models": models})})
        result = read(service, user_id)
        service.store.remember(command_id, "configure_model_defaults", request, result)
        return result


def initial(service, user_id):
    defaults = read(service, user_id)
    if defaults["model"] is None:
        raise ValueError("Choose a model for this Session or save user model defaults first")
    return deepcopy(defaults["model"]), deepcopy(defaults["models"]), defaults["revision"]


def apply(service, session_id, *, defaults_revision, apply_to_waiting=True, command_id):
    if type(defaults_revision) is not int or defaults_revision < 0:
        raise ValueError("defaults_revision must be a nonnegative integer")
    if type(apply_to_waiting) is not bool:
        raise ValueError("apply_to_waiting must be a boolean")
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("command_id is required")
    session = service.store.require("research_sessions", session_id)
    user_id = json.loads(session["scope"])["user_id"]
    request = {"session_id": session_id, "defaults_revision": defaults_revision, "apply_to_waiting": apply_to_waiting}
    with models.coordinate_update(service, session_id, command_id=command_id, apply_to_waiting=apply_to_waiting), \
            service.store.transaction(session_id, owners=[("user_models", user_id)], command_id=command_id):
        saved = service.store.replay(command_id, "apply_model_defaults", request)
        if saved:
            return saved
        model, choices, revision = initial(service, user_id)
        if revision != defaults_revision:
            raise Conflict("User model defaults changed; read the current choices before applying")
        before = models.configuration(service, session_id)
        values = models.initial_values(choices)
        values.setdefault("default", {"fallback_models": []})["defaults_revision"] = revision
        rows = {row["actor"]: row for row in service.store.all(
            "SELECT actor,config,revision FROM research_role_models WHERE session_id=:session", {"session": session_id})}
        for actor in rows.keys() | values.keys():
            previous = json.loads(rows[actor]["config"]) if actor in rows else {}
            value = values.get(actor, {"inherit": True})
            modes = value.get("modes", {})
            for mode in previous.get("modes", {}).keys() | modes.keys():
                modes[mode] = {**modes.get(mode, {"inherit": True}),
                               "revision": previous.get("modes", {}).get(mode, {}).get("revision", 0) + 1}
            if modes:
                value["modes"] = modes
            service.db.execute("""INSERT INTO research_role_models(session_id,actor,config,revision,updated_at)
                VALUES(:session,:actor,:config,:revision,:updated)
                ON CONFLICT(session_id,actor) DO UPDATE SET config=excluded.config,
                revision=excluded.revision,updated_at=excluded.updated_at""",
                {"session": session_id, "actor": actor, "config": encode(value),
                 "revision": rows[actor]["revision"] + 1 if actor in rows else 1, "updated": now()})
        service.db.execute("UPDATE research_sessions SET model=:model WHERE id=:session",
                            {"model": encode(model), "session": session_id})
        effective = models.configuration(service, session_id)
        updated = (models.enqueue_updates(service, session_id, before, effective, command_id)
                   if apply_to_waiting else [])
        result = {**effective, "updated_runs": updated}
        for actor, choice in {"default": effective["default"], **effective["roles"]}.items():
            service.store.event(session_id, "models_updated", {"actor": actor, "revision": choice["revision"],
                "defaults_revision": revision, "updated_runs": updated if actor == "default" else [],
                "apply_to_waiting": apply_to_waiting, "command_id": command_id})
        service.store.remember(command_id, "apply_model_defaults", request, result)
        return result
