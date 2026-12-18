"""Copilot model selection uses the Session's existing model command outbox."""
from datetime import datetime
import json

from aros_research.core import models
from aros_research.storage.sql import json_text

ACTIVE = {"pending_create", "ready", "running", "waiting", "paused"}


def enqueue_selection(service, session_id, actor, before, after, command_id):
    if actor not in {"Copilot", models._role_source(before, "Copilot"), models._role_source(after, "Copilot")}:
        return []
    selected = after["roles"].get(models._role_source(after, "Copilot"), after["default"])
    updated = []
    for row in service.store.all("""SELECT run_id,status FROM research_observer_runs
            WHERE session_id=:session AND role='copilot'
            AND status IN ('pending_create','ready','running','waiting','paused')""", {"session": session_id}):
        service.store.enqueue(session_id, row["run_id"], "model", {
            "model": selected["model"], "fallback_models": selected.get("fallback_models", [])},
            f"{command_id}:{row['run_id']}")
        updated.append(row["run_id"])
    return updated


def recover_selection(service, run_id):
    """Deliver a retained configuration intent missed by older Copilot readers.

    A configuration predating creation also applies: an old reader could copy
    the previous Copilot's route into a new Run. Later future-only choices do
    not change existing work. No new intent or control command is invented.
    """
    row = service.store.one("SELECT * FROM research_observer_runs WHERE run_id=:run", {"run": run_id})
    if row["status"] not in ACTIVE:
        return
    with service.store.transaction(row["session_id"]):
        if service.store.one("SELECT 1 FROM research_outbox WHERE run_id=:run AND operation='model' LIMIT 1", {"run": run_id}):
            return
        choices = models.configuration(service, row["session_id"])
        source = models._role_source(choices, "Copilot")
        revisions = {source: choices["default"]["revision"] if source == "default" else choices["roles"][source]["revision"]}
        if source == "default" and "Copilot" in choices["roles"]:
            revisions["Copilot"] = choices["roles"]["Copilot"]["revision"]
        actor = json_text(service.db.dialect, "data", "actor")
        revision = json_text(service.db.dialect, "data", "revision")
        params, candidates = {"session": row["session_id"]}, []
        for index, (name, value) in enumerate(revisions.items()):
            candidates.append(f"({actor}=:actor{index} AND {revision}=:revision{index})")
            params.update({f"actor{index}": name, f"revision{index}": str(value)})
        event = service.store.one(f"""SELECT data,created_at FROM research_events WHERE session_id=:session
            AND kind='models_updated' AND ({' OR '.join(candidates)}) ORDER BY seq DESC LIMIT 1""", params)
        if event is None:
            return
        data = json.loads(event["data"])
        command = service.store.one("SELECT id,request FROM research_commands WHERE id=:id AND operation='configure_models'",
                                    {"id": data.get("command_id")})
        if command is None:
            return
        request = json.loads(command["request"])
        before_creation = datetime.fromisoformat(event["created_at"]) <= datetime.fromisoformat(row["created_at"])
        if not before_creation and request.get("apply_to_waiting") is not True:
            return
        selected = choices["roles"].get(source, choices["default"])
        native = json.loads(row["snapshot"] or "null") or {}
        spec = native.get("spec", json.loads(row["spec"]))
        if before_creation and models.same_choice(spec["model"], spec.get("fallback_models", []), selected):
            return
        command_id = f"{command['id']}:{run_id}"
        service.store.enqueue(row["session_id"], run_id, "model", {
            "model": selected["model"], "fallback_models": selected.get("fallback_models", [])}, command_id)
        service.store.event(row["session_id"], "outbox_delivery_changed", {
            "command_id": command_id, "run_id": run_id, "operation": "model", "error": None})
