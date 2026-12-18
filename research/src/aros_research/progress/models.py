"""Progress uses explicit choices first, then declared same-account costs."""
from copy import deepcopy
from datetime import datetime, timedelta, timezone
import json
import math

from aros_research.client import HarnessError
from aros_research.context.capacity import output_limit
from aros_research.core import models
from aros_research.core.store import encode, identity
from aros_research.observers.runs import with_output_limit
from aros_research.storage.sql import json_text
from .context import INPUT_TOKENS, OUTPUT_TOKENS

ACTOR = "Memory/Progress"
ROUTE_FIELDS = ("provider", "base_url", "api_key_env", "credential_ref",
                "provider_options", "request_timeout_ms")
MODEL_WAITS = {"configuration", "model_error", "model_recovery", "provider_unavailable"}


def for_run(model):
    maximum = output_limit(model)
    if maximum is None:
        return deepcopy(model)
    declared = (model.get("capabilities") or {}).get("max_output_tokens")
    if type(declared) is int and declared > 0:
        maximum = min(maximum, declared)
    return with_output_limit(model, maximum)


def explanation_output_tokens(*choices):
    limits = [value for choice in choices for value in (
        output_limit(choice), (choice.get("capabilities") or {}).get("max_output_tokens"))
        if type(value) is int and value > 0]
    return min([OUTPUT_TOKENS, *limits])


def _price(metadata):
    value = metadata.get("pricing") or {}
    costs = [value.get("input_per_million"), value.get("output_per_million")]
    if (not value.get("currency") or any(type(cost) not in {int, float} or
            not math.isfinite(cost) or cost < 0 for cost in costs)):
        return None
    return value["currency"], costs[0] * INPUT_TOKENS + costs[1] * OUTPUT_TOKENS


def _eligible(metadata):
    caps = metadata.get("capabilities") or {}
    return (caps.get("tool_use") is True and
            (metadata.get("context_window") or 0) >= INPUT_TOKENS + OUTPUT_TOKENS and
            (metadata.get("input_token_limit") or INPUT_TOKENS) >= INPUT_TOKENS and
            (metadata.get("max_output_tokens") or caps.get("max_output_tokens") or OUTPUT_TOKENS) >= OUTPUT_TOKENS)


def _configuration(service, session_id):
    choices = models.configuration(service, session_id)
    role = choices["roles"].get(ACTOR)
    explicit = bool(role and not role.get("inherit"))
    selected = role if explicit else choices["default"]
    key = {"actor": ACTOR if explicit else "default", "revision": selected["revision"],
           "model": selected["model"], "fallback_models": selected.get("fallback_models", [])}
    if not explicit:
        key["role_revision"] = role["revision"] if role else 0
    return selected, key, explicit


def configuration_key(service, session_id):
    return _configuration(service, session_id)[1]


def _saved_configuration(selection):
    key = (selection or {}).get("configuration")
    if key is None or "default_revision" not in key:
        return key
    role = key.get("role")
    explicit = bool(role and not role.get("inherit"))
    result = {"actor": ACTOR if explicit else "default",
              "revision": role["revision"] if explicit else key["default_revision"],
              "model": role["model"] if explicit else key["default_model"],
              "fallback_models": key.get("fallback_models", [])}
    if not explicit:
        result["role_revision"] = role["revision"] if role else 0
    return result


def changed(service, session_id, selection):
    saved = _saved_configuration(selection)
    current = configuration_key(service, session_id)
    if saved is None or saved == current:
        return False
    revisions = [(current["actor"], current["revision"])]
    if current["actor"] == "default":
        revisions = []
        if saved["actor"] != "default" or saved["revision"] != current["revision"]:
            revisions.append(("default", current["revision"]))
        if saved["actor"] != "default" or saved.get("role_revision", 0) != current["role_revision"]:
            revisions.append((ACTOR, current["role_revision"]))
    actor = json_text(service.db.dialect, "data", "actor")
    revision = json_text(service.db.dialect, "data", "revision")
    events = [service.store.one(f"""SELECT seq,data FROM research_events WHERE session_id=:session
        AND kind='models_updated' AND {actor}=:actor AND {revision}=:revision ORDER BY seq DESC LIMIT 1""",
        {"session": session_id, "actor": name, "revision": str(value)}) for name, value in revisions if value]
    event = max((item for item in events if item), key=lambda item: item["seq"], default=None)
    if event is None:
        return False
    data = json.loads(event["data"])
    if "apply_to_waiting" in data:
        return data["apply_to_waiting"] is True
    # Older events omitted the propagation flag, but the original command did not.
    actor = json_text(service.db.dialect, "request", "actor")
    session = json_text(service.db.dialect, "request", "session_id")
    for command in service.store.all(f"""SELECT request,result FROM research_commands
            WHERE operation='configure_models' AND {session}=:session AND {actor}=:actor""",
            {"session": session_id, "actor": data["actor"]}):
        result = json.loads(command["result"])
        choice = result["default"] if data["actor"] == "default" else result["roles"].get(data["actor"], {})
        if choice.get("revision") == data["revision"]:
            return json.loads(command["request"]).get("apply_to_waiting") is True
    return False


def applied_selection(request, checkpoint):
    adopted = checkpoint.get("progress_model_selection")
    return adopted["selection"] if adopted else request.get("model_selection")


def select(service, session_id):
    """Call outside SQL. Host directories retain provider/account semantics.

    Reuse the previous selection for the same source configuration. An explicit
    role change or default account/model change reselects; no per-poll discovery.
    Missing or incomparable metadata keeps the user's existing model.
    """
    selected, configuration, explicit = _configuration(service, session_id)
    base = deepcopy(selected["model"])
    fallbacks = deepcopy(selected.get("fallback_models", []))
    at = datetime.now(timezone.utc)
    key = {"configuration": configuration, "selected_at": at.isoformat()}
    if explicit:
        return base, fallbacks, key
    saved = service.store.one("""SELECT j.request,r.spec,r.checkpoint FROM research_progress_jobs j
        JOIN research_observer_runs r ON r.run_id=j.run_id WHERE j.session_id=:session
        ORDER BY j.created_at DESC,j.id DESC LIMIT 1""", {"session": session_id})
    adopted = json.loads(saved["checkpoint"]).get("progress_model_selection") if saved else None
    old = applied_selection(json.loads(saved["request"]), json.loads(saved["checkpoint"])) if saved else None
    if old and _saved_configuration(old) == configuration and at - datetime.fromisoformat(old["selected_at"]) < timedelta(days=1):
        previous = adopted["model"] if adopted else json.loads(saved["spec"])["model"]
        previous = base if previous["model"] == base["model"] else {
            field: deepcopy(previous[field]) for field in (*ROUTE_FIELDS, "model", "context_window", "capabilities", "pricing")
            if field in previous}
        return previous, fallbacks, {**old, "configuration": configuration}
    catalog = getattr(service.gateway, "model_catalog", None)
    if catalog is None:
        return base, fallbacks, key
    try:
        native = catalog(base)
        entries = deepcopy((native.get("aros_metadata") or {}).get("models", {}))
        metadata = getattr(service.gateway, "model_metadata", None)
        if metadata and entries:
            reference = metadata(base, list(entries))
            for ident, declared in reference.get("models", {}).items():
                if ident in entries:
                    native_entry = entries[ident]
                    entries[ident] = {**declared, **native_entry,
                        "capabilities": {**declared.get("capabilities", {}), **native_entry.get("capabilities", {})}}
    except (HarnessError, OSError, ValueError):
        return base, fallbacks, key
    candidates = {ident: (declared, _price(declared)) for ident, declared in entries.items()
                  if _eligible(declared) and _price(declared) is not None}
    currencies = {cost[0] for _, cost in candidates.values()}
    baseline_price = _price(entries.get(base["model"], {})) or _price(base)
    currency = baseline_price[0] if baseline_price else next(iter(currencies)) if len(currencies) == 1 else None
    comparable = [(cost[1], ident, declared) for ident, (declared, cost) in candidates.items()
                  if cost[0] == currency]
    if not comparable:
        return base, fallbacks, key
    _, ident, declared = min(comparable, key=lambda item: (item[0], item[1]))
    if ident == base["model"]:
        return base, fallbacks, key
    choice = {field: deepcopy(base[field]) for field in ROUTE_FIELDS if field in base}
    choice.update(model=ident, **{field: deepcopy(declared[field])
                                 for field in ("context_window", "capabilities", "pricing") if field in declared})
    return choice, fallbacks, key


def recover(service, job, outcome, *, command_id=None, start=True):
    """Apply a changed effective choice to this Progress Run, not Main's outbox."""
    row = service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run", {"run": job["run_id"]})
    checkpoint = json.loads(row["checkpoint"])
    command = checkpoint.get("progress_model_update")
    replay = service.store.replay(command_id, "progress.refresh", {"session_id": job["session_id"]})
    if replay is not None and (not command or command.get("refresh_command_id") != command_id
                              or command["status"] not in {"planned", "accepted"}):
        return False
    if command is None or command["status"] in {"applied", "conflict"}:
        if outcome["status"] != "waiting" or outcome.get("waiting_reason") not in MODEL_WAITS:
            return False
        if command_id is None:
            if command and _saved_configuration(command["selection"]) == configuration_key(service, job["session_id"]):
                return False
            if not changed(service, job["session_id"], applied_selection(json.loads(job["request"]), checkpoint)):
                return False
        model, fallbacks, selection = select(service, job["session_id"])
        with service.store.transaction(job["session_id"], command_id=command_id):
            current = service.store.require("research_progress_jobs", job["id"])
            row = service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run", {"run": job["run_id"]})
            checkpoint = json.loads(row["checkpoint"])
            if (current["state"] != "running" or configuration_key(service, job["session_id"]) != selection["configuration"]
                    or (command_id is None and not changed(service, job["session_id"],
                        applied_selection(json.loads(current["request"]), checkpoint)))):
                return False
            command = checkpoint.get("progress_model_update")
            if command is None or (command["status"] in {"applied", "conflict"} and (
                    command_id is not None or _saved_configuration(command["selection"]) != selection["configuration"])):
                command = {"command_id": identity("progress-model"), "expected_revision": outcome["revision"],
                           "model": for_run(model), "fallback_models": [for_run(item) for item in fallbacks],
                           "selection": selection, "status": "planned", "refresh_command_id": command_id}
                checkpoint["progress_model_update"] = command
                service.db.execute("UPDATE research_observer_runs SET checkpoint=:checkpoint WHERE run_id=:run",
                                   {"checkpoint": encode(checkpoint), "run": job["run_id"]})
            if command_id is not None:
                service.store.remember(command_id, "progress.refresh", {"session_id": job["session_id"]}, job["id"])
    elif command_id is not None:
        with service.store.transaction(job["session_id"], command_id=command_id):
            service.store.remember(command_id, "progress.refresh", {"session_id": job["session_id"]}, job["id"])
    if not start:
        return False
    if command["status"] == "planned":
        try:
            snapshot = service.gateway.update_model(job["run_id"], command["model"], command["command_id"],
                fallback_models=command["fallback_models"], expected_revision=command["expected_revision"])
        except HarnessError as exc:
            if exc.status != 409:
                raise
            snapshot = None
            status = "conflict"
        else:
            status = "accepted"
    elif command["status"] == "accepted":
        snapshot = service.gateway.get(job["run_id"])
        status = "accepted"
    else:
        return False
    if snapshot is not None:
        native = snapshot["spec"]
        routes = [(native["model"], command["model"]), *zip(native.get("fallback_models", []), command["fallback_models"])]
        if ((snapshot.get("pending_model_update") or {}).get("command_id") != command["command_id"]
                and len(native.get("fallback_models", [])) == len(command["fallback_models"])
                and all(all(actual.get(key) == value for key, value in wanted.items()) for actual, wanted in routes)):
            status = "applied"
    if status == command["status"]:
        return False
    with service.store.transaction(job["session_id"]):
        row = service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run", {"run": job["run_id"]})
        checkpoint = json.loads(row["checkpoint"])
        if checkpoint.get("progress_model_update") != command:
            return True
        checkpoint["progress_model_update"] = {**command, "status": status}
        if status == "applied":
            checkpoint["progress_model_selection"] = {key: command[key] for key in ("selection", "model", "fallback_models")}
        service.db.execute("UPDATE research_observer_runs SET checkpoint=:checkpoint WHERE run_id=:run",
                           {"checkpoint": encode(checkpoint), "run": job["run_id"]})
        service.store.event(job["session_id"], "progress_updated", {"job_id": job["id"], "run_id": job["run_id"]})
    return True
