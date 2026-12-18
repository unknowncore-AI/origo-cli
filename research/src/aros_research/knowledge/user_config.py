"""User/workspace Knowledge choices; Harness owns their shared allowance."""
from copy import deepcopy
import json

from aros_protocol import ModelConfig

from ..client import HarnessError
from ..core.models import validate_model
from ..core.store import now
from ..database import local_path
from ._storage import encoded, identity, normalize_scope, operation_lock
from .client import UniverseConflict
from .download import AcquisitionLimits

UNSET = object()
DEFAULT_ACQUISITION = {"max_bytes": None, "transfer_timeout": None, "network_timeout": 30}


def _acquisition(value):
    if value is None:
        return dict(DEFAULT_ACQUISITION)
    if not isinstance(value, dict) or value.keys() != DEFAULT_ACQUISITION.keys():
        raise ValueError("acquisition must contain max_bytes, transfer_timeout and network_timeout")
    if value["network_timeout"] is None:
        raise ValueError("network_timeout must be positive and finite")
    AcquisitionLimits(max_bytes=value["max_bytes"], timeout=value["transfer_timeout"],
                      network_timeout=value["network_timeout"])
    return dict(value)


def _owner(scope):
    return {key: value for key, value in normalize_scope(scope).items() if key != "project_id"}


def _positive(value, name):
    if value is not None and (type(value) is not int or value <= 0):
        raise ValueError(name + " must be a positive integer or null")


def _model(value):
    validate_model(value)
    if value.keys() - ModelConfig.__annotations__.keys():
        raise ValueError("Use ModelConfig fields and credential references, not inline credentials")
    return deepcopy(value)


class UserKnowledgeConfig:
    def __init__(self, knowledge):
        self.knowledge = knowledge
        self.db = knowledge.db
        self.gateway = knowledge.gateway

    def _row(self, key):
        return self.db.execute("SELECT * FROM knowledge_user_config WHERE key=:key", {"key": key}).fetchone()

    @staticmethod
    def _group_id(scope):
        return "knowledge-user-" + identity(scope)

    def _group(self, scope):
        try:
            group = self.gateway.budget_group(self._group_id(scope))
        except HarnessError as error:
            if error.status == 404:
                return None
            raise
        if normalize_scope(group["scope"]) != scope or group.get("session_id") is not None:
            raise UniverseConflict("conflict", "Knowledge allowance belongs to another owner")
        return group

    def _view(self, scope, row, group):
        config = json.loads(row["config_json"]) if row else {
            "model": None, "fallback_models": [], "budget": {}, "max_total_tokens": None}
        config["acquisition"] = _acquisition(config.get("acquisition"))
        return {"scope": scope, "revision": row["revision"] if row else 0,
                "configured": bool(config["model"]), **config,
                "max_total_tokens": group.get("max_total_tokens") if group else config["max_total_tokens"],
                "budget_group_id": self._group_id(scope), "usage": group["usage"] if group else None}

    def get(self, scope, *, include_usage=True):
        scope = _owner(scope)
        return self._view(scope, self._row(identity(scope)), self._group(scope) if include_usage else None)

    def ensure_allowance(self, scope):
        """Reuse the workspace allowance without requiring a research LLM."""
        scope = _owner(scope)
        # Configuration commits only after its native allowance exists. Do not
        # fetch the complete cost/usage history before every embedding batch;
        # Harness checks the current allowance when admitting the actual call.
        if self._row(identity(scope)) is None:
            try:
                self.configure(scope, expected_revision=0,
                    command_id="knowledge-embedding-allowance:" + identity(scope))
            except UniverseConflict:
                # A concurrent model/budget configuration may have created the
                # same native group while this caller held an older revision.
                if self._row(identity(scope)) is None:
                    raise
        return self._group_id(scope)

    def _command(self, key):
        return self.db.execute("SELECT * FROM knowledge_user_commands WHERE key=:key", {"key": key}).fetchone()

    @staticmethod
    def _result(row):
        result = json.loads(row["result_json"])
        if "error" in result:
            raise HarnessError(result["status"], result["error"])
        result["acquisition"] = _acquisition(result.get("acquisition"))
        return result

    def configure(self, scope, *, model=UNSET, fallback_models=UNSET, budget=UNSET,
                  max_total_tokens=UNSET, acquisition=UNSET, expected_revision, command_id):
        """Update future choices, with a durable receipt for each caller command.

        A pending allowance write is completed before a later configuration can
        advance. Its exact native CAS is saved before I/O, including on restart.
        """
        scope = _owner(scope)
        if type(expected_revision) is not int or expected_revision < 0:
            raise ValueError("expected_revision must be a nonnegative integer")
        if not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("command_id is required")
        changes = {}
        if model is not UNSET:
            changes["model"] = _model(model) if model is not None else None
        if fallback_models is not UNSET:
            if not isinstance(fallback_models, (list, tuple)):
                raise ValueError("fallback_models must be an ordered array")
            changes["fallback_models"] = [_model(item) for item in fallback_models]
        if budget is not UNSET:
            budget = {} if budget is None else deepcopy(budget)
            if not isinstance(budget, dict) or budget.keys() - {"max_turns", "max_total_tokens"}:
                raise ValueError("budget must contain RunBudget fields only")
            for name, value in budget.items():
                _positive(value, name)
                if name == "max_turns" and value is not None and value > 2**32 - 1:
                    raise ValueError("max_turns must fit uint32")
            changes["budget"] = budget
        if max_total_tokens is not UNSET:
            _positive(max_total_tokens, "max_total_tokens")
            changes["max_total_tokens"] = max_total_tokens
        if acquisition is not UNSET:
            changes["acquisition"] = _acquisition(acquisition)
        request = {**changes, "expected_revision": expected_revision}
        key, command = identity(scope), identity([scope, command_id])
        lock = local_path(self.knowledge.state_path).parent / "knowledge-user-config" / (key + ".lock")
        with operation_lock(self.knowledge.state_path, lock, "knowledge-user-config", key) as check:
            saved = self._command(command)
            if saved:
                if saved["operation"] != "configure" or json.loads(saved["request_json"])["request"] != request:
                    raise UniverseConflict("conflict", "Knowledge command already has a different request")
                return self._result(saved) if saved["result_json"] else self._complete(saved, check)
            pending = self.db.execute("""SELECT * FROM knowledge_user_commands
                WHERE scope_json=:scope AND operation='configure' AND result_json IS NULL""",
                {"scope": encoded(scope)}).fetchall()
            for previous in pending:
                try:
                    self._complete(previous, check)
                except HarnessError:
                    if self._command(previous["key"])["result_json"] is None:
                        raise
            row = self._row(key)
            if (row["revision"] if row else 0) != expected_revision:
                raise UniverseConflict("conflict", "Knowledge configuration revision changed")
            config = json.loads(row["config_json"]) if row else {
                "model": None, "fallback_models": [], "budget": {}, "max_total_tokens": None}
            config["acquisition"] = _acquisition(config.get("acquisition"))
            config.update(changes)
            group = self._group(scope)
            update = None
            if group is None or ("max_total_tokens" in changes and group.get("max_total_tokens") != config["max_total_tokens"]):
                update = {"command_id": "knowledge-config:" + command,
                          "expected_revision": group["revision"] if group else 0}
            intent = {"request": request, "config": config, "budget_update": update}
            check()
            with self.db.transaction(write=True, owner=("knowledge-user-config", key)):
                self.db.execute("""INSERT INTO knowledge_user_commands
                    (key,scope_json,operation,request_json) VALUES(:key,:scope,'configure',:request)""",
                    {"key": command, "scope": encoded(scope), "request": encoded(intent)})
            return self._complete(self._command(command), check)

    def _complete(self, row, check):
        scope, intent = json.loads(row["scope_json"]), json.loads(row["request_json"])
        key, request = identity(scope), intent["request"]
        config = intent["config"]
        update = intent["budget_update"]
        try:
            group = (self.gateway.update_budget_group(self._group_id(scope), scope,
                     config["max_total_tokens"], **update) if update else self._group(scope))
        except HarnessError as error:
            # A definitive rejection is replayable too; a transport failure
            # retains the original pending command and its frozen native CAS.
            if error.status in {400, 403, 404, 409, 422}:
                check()
                with self.db.transaction(write=True, owner=("knowledge-user-config", key)):
                    self.db.execute("UPDATE knowledge_user_commands SET result_json=:result WHERE key=:key",
                        {"key": row["key"], "result": encoded({"status": error.status, "error": error.error})})
            raise
        revision, timestamp = request["expected_revision"] + 1, now()
        result = self._view(scope, {"revision": revision, "config_json": encoded(config)}, group)
        check()
        with self.db.transaction(write=True, owner=("knowledge-user-config", key)):
            self.db.execute("""INSERT INTO knowledge_user_config(key,scope_json,revision,config_json,created_at,updated_at)
                VALUES(:key,:scope,:revision,:config,:now,:now) ON CONFLICT(key) DO UPDATE SET
                revision=excluded.revision,config_json=excluded.config_json,updated_at=excluded.updated_at""",
                {"key": key, "scope": encoded(scope), "revision": revision, "config": encoded(config), "now": timestamp})
            self.db.execute("UPDATE knowledge_user_commands SET result_json=:result WHERE key=:key",
                {"key": row["key"], "result": encoded(result)})
        return result

    def spec(self, scope, operation_id, *, configuration=None):
        """Return a new admission template; consumers persist it with their task.

        Pass one local get(include_usage=False) snapshot when also recording its
        configuration revision, so a concurrent edit cannot mix two versions.
        """
        scope = normalize_scope(scope)
        if not isinstance(operation_id, str) or not operation_id.strip():
            raise ValueError("operation_id is required")
        config = deepcopy(configuration) if configuration is not None else self.get(scope, include_usage=False)
        if config["scope"] != _owner(scope):
            raise ValueError("Knowledge configuration must belong to the task user/workspace")
        if config["model"] is None:
            return None
        from .delegation import run_policy
        return {"run_id": "user-knowledge-" + identity([scope, operation_id]), "scope": scope,
                "domain": {"kind": "research_task", "id": "user-knowledge:" + operation_id},
                "model": config["model"], "fallback_models": config["fallback_models"],
                "budget": config["budget"], "budget_group_id": self._group_id(_owner(scope)),
                **run_policy({}, config["model"]),
                "messages": [], "tools": [], "workspace_root": self.gateway.capabilities()["workspace_root"],
                "working_directory": "."}
