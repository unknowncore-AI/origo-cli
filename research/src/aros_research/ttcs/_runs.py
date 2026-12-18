"""Durable auxiliary-domain Run associations, not a model/tool executor."""
from __future__ import annotations

import json

from aros_research.loop_compat import metadata
from contextlib import closing, contextmanager
from hashlib import sha256
from pathlib import Path
from typing import Any, Iterator

from aros_research.database import connect, local_path, migrate, transaction as database_transaction
from aros_research.harness import RunGateway
from aros_research.client import HarnessError
from aros_research.storage.locks import operation_lock
from aros_research.storage.sql import json_text
from .run_projection import cancelled_projection, control_projection, observations_projection, pending_projection, rejected_projection, snapshot_projection


def encode(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


def digest(value: Any) -> str:
    return sha256(encode(value).encode()).hexdigest()


@contextmanager
def transaction(path: str | Path, *, write: bool = False, owner=None) -> Iterator[Any]:
    with database_transaction(path, write=write, owner=owner) as db:
        yield db


class Conflict(ValueError):
    """An existing identity or revision has different content."""


class NotReady(ValueError):
    """The requested result has not reached its required boundary."""


TERMINAL = {"completed", "cancelled", "failed"}


def input_for_run(message, run_id):
    suffix = ":" + run_id
    identifier = message["message_id"]
    return {**message, "message_id": identifier if identifier.endswith(suffix) else identifier + suffix}


def cancelled_before_create(dialect, *, control="control_data"):
    return cancelled_projection(dialect, control=control)


def pending_binding(dialect, *, control="control_data", cursor="cursor"):
    return pending_projection(dialect, control=control, cursor=cursor)


def binding_status(dialect, *, control="control_data"):
    return (f"COALESCE({json_text(dialect, control, 'snapshot', 'status')}, CASE WHEN "
            f"{cancelled_before_create(dialect, control=control)} THEN 'cancelled' WHEN "
            f"{rejected_projection(dialect, control=control)} THEN 'failed' END)")


class RunBindings:
    """Keep dispatch receipts/projections; Harness alone advances Run state."""

    def __init__(self, path: str | Path, gateway: RunGateway, *, before_create=None):
        self.path, self.gateway = path, gateway
        self.before_create = before_create
        db = connect(path)
        try:
            migrate(db, "auxiliary_0002")
        finally:
            db.close()

    @staticmethod
    def attach(db, owner, branch_id, spec):
        db.execute("""INSERT INTO auxiliary_runs(owner,branch_id,run_id,spec,control_data)
            VALUES(:owner,:branch_id,:run_id,:spec,:control) ON CONFLICT(run_id) DO NOTHING""",
            dict(owner=owner, branch_id=branch_id, run_id=spec["run_id"], spec=encode(spec),
                 control=encode(control_projection(spec))))
        saved = db.execute("SELECT owner,branch_id FROM auxiliary_runs WHERE run_id=:run", {"run": spec["run_id"]}).fetchone()
        if saved["owner"] != owner or saved["branch_id"] != branch_id:
            raise Conflict("Run is already associated with another task")

    @staticmethod
    def reserve(db: Any, owner: str, branch_id: str, spec: dict, *, initial_job_deliveries=(),
                initial_context_refresh=False, create_command_id=None) -> None:
        RunBindings.attach(db, owner, branch_id, spec)
        options = {"initial_job_deliveries": list(initial_job_deliveries)} if initial_job_deliveries else {}
        if initial_context_refresh:
            options["initial_context_refresh"] = True
        payload = {"spec": spec, **options} if options else spec
        RunBindings.enqueue(db, owner, branch_id, "create", payload, "create", native_command_id=create_command_id)

    @staticmethod
    def enqueue(db: Any, owner: str, branch_id: str, operation: str,
                payload: dict, command_id: str, *, native_command_id=None) -> None:
        if not command_id.strip():
            raise ValueError("command_id must not be empty")
        identity = native_command_id if native_command_id is not None else "aux-" + digest([owner, branch_id, command_id])
        if operation == "input":
            run_id = db.execute("SELECT run_id FROM auxiliary_runs WHERE owner=:owner AND branch_id=:branch",
                                {"owner": owner, "branch": branch_id}).fetchone()[0]
            payload = input_for_run(payload, run_id)
        db.execute("""INSERT INTO auxiliary_commands(command_id,owner,branch_id,operation,payload)
            VALUES(:command_id,:owner,:branch_id,:operation,:payload)
            ON CONFLICT(command_id) DO NOTHING""",
            dict(command_id=identity, owner=owner, branch_id=branch_id, operation=operation, payload=encode(payload)))
        old = db.execute("SELECT * FROM auxiliary_commands WHERE command_id=:command_id",
                         {"command_id": identity}).fetchone()
        previous = json.loads(old["payload"])
        if operation == "input" and old["operation"] == operation:
            previous = input_for_run(previous, run_id)
        if old["operation"] != operation or encode(previous) != encode(payload):
            raise Conflict("command_id already identifies a different command")

    def rows(self, owner: str) -> list[dict]:
        with transaction(self.path) as db:
            rows = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid", {"owner": owner}).fetchall()
        return [dict(row) for row in rows]

    def input_delivery(self, owner, command_id):
        receipts = []
        with transaction(self.path) as db:
            for row in db.execute("SELECT branch_id,run_id FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid",
                                  {"owner": owner}).fetchall():
                identity = "aux-" + digest([owner, row["branch_id"], command_id])
                receipt_field = json_text(db.dialect, "r.control_data", "observations", "input_receipts")
                command = db.execute(f"""SELECT c.delivered,{receipt_field} AS receipt FROM auxiliary_commands c
                    JOIN auxiliary_runs r USING(owner,branch_id) WHERE c.command_id=:id AND c.operation='input'""",
                    {"id": identity}).fetchone()
                if command is None:
                    continue
                receipt = json.loads(command["receipt"]).get(identity) if command["receipt"] else None
                receipt = json.loads(receipt["receipt"]) if receipt else None
                receipts.append({"branch_id": row["branch_id"], "run_id": row["run_id"],
                    **({key: value for key, value in receipt.items() if key != "message_id"} if receipt else
                       {"status": "settled" if command["delivered"] else "queued"})})
        return receipts

    @staticmethod
    def _snapshot(db: Any, run_id: str, snapshot: dict, *, observed=None) -> None:
        if snapshot["spec"]["run_id"] != run_id:
            raise ValueError("Harness returned a different Run identity")
        lock = " FOR UPDATE" if db.dialect == "postgresql" else ""
        row = db.execute(f"SELECT snapshot,control_data FROM auxiliary_runs WHERE run_id=:run_id{lock}", {"run_id": run_id}).fetchone()
        old = metadata(json.loads(row["snapshot"])) if row["snapshot"] else None
        changed = old is None or snapshot["revision"] >= old["revision"] and snapshot != old
        control = json.loads(row["control_data"])
        missing_calls = "pending_tool_calls" not in (control.get("snapshot") or {})
        missing_errors = "tool_errors" not in control.get("observations", {})
        delivered = observed is not None and control.get("observed") != observed
        if not changed and not missing_calls and not missing_errors and not delivered:
            return
        control["snapshot"] = snapshot_projection(snapshot if changed else old)
        if delivered:
            control["observed"] = observed
        if missing_errors:
            observations = db.execute("SELECT observations FROM auxiliary_runs WHERE run_id=:run", {"run": run_id}).fetchone()
            control["observations"] = observations_projection(json.loads(observations["observations"]))
        if changed:
            db.execute("UPDATE auxiliary_runs SET snapshot=:snapshot,control_data=:control WHERE run_id=:run_id",
                       dict(snapshot=encode(snapshot), control=encode(control), run_id=run_id))
        else:
            db.execute("UPDATE auxiliary_runs SET control_data=:control WHERE run_id=:run_id",
                       dict(control=encode(control), run_id=run_id))

    @staticmethod
    def _observations(db, run_id, observations, *, cursor=None):
        lock = " FOR UPDATE" if db.dialect == "postgresql" else ""
        row = db.execute(f"SELECT control_data FROM auxiliary_runs WHERE run_id=:run{lock}", {"run": run_id}).fetchone()
        control = json.loads(row["control_data"])
        control["observations"] = observations_projection(observations)
        if isinstance(control.get("snapshot"), dict) and "pending_tool_calls" not in control["snapshot"]:
            snapshot = db.execute("SELECT snapshot FROM auxiliary_runs WHERE run_id=:run", {"run": run_id}).fetchone()
            control["snapshot"] = snapshot_projection(metadata(json.loads(snapshot["snapshot"]))) if snapshot["snapshot"] else None
        db.execute("""UPDATE auxiliary_runs SET observations=:observations,control_data=:control,
            cursor=COALESCE(:cursor,cursor) WHERE run_id=:run""",
            dict(observations=encode(observations), control=encode(control), cursor=cursor, run=run_id))

    def flush(self, owner: str) -> None:
        with closing(connect(self.path)) as db:
            if db.execute("""SELECT 1 FROM auxiliary_commands WHERE owner=:owner
                AND delivered=0 AND operation!='trace_export' LIMIT 1""", {"owner": owner}).fetchone() is None:
                return
        path = local_path(self.path).with_suffix(".auxiliary-commands") / digest(owner)
        with operation_lock(self.path, path, "auxiliary-commands", owner) as check:
            self._flush(owner, check)

    def _flush(self, owner, check):
        after, failure, blocked = 0, None, set()
        while True:
            with transaction(self.path) as db:
                row = db.execute("""SELECT c.*,r.run_id,r.control_data FROM auxiliary_commands c
                    JOIN auxiliary_runs r USING(owner,branch_id)
                    WHERE c.owner=:owner AND c.delivered=0 AND c.operation!='trace_export' AND c.ordinal>:after
                    ORDER BY c.ordinal LIMIT 1""", {"owner": owner, "after": after}).fetchone()
            if row is None:
                break
            after = row["ordinal"]
            if row["branch_id"] in blocked:
                continue
            check()
            try:
                self._dispatch(row, check)
            except Exception as error:
                check()
                blocked.add(row["branch_id"])
                if failure is None:
                    failure = error
        if failure is not None:
            raise failure

    def _dispatch(self, row, check):
        control = json.loads(row["control_data"])
        if control["snapshot"] is None and control["observations"].get("rejected_before_create"):
            check()
            with transaction(self.path, write=True, owner=("auxiliary-run", row["run_id"])) as db:
                self._settle_rejected(db, row)
            return
        if self._cancel_pending(row, check):
            return
        payload, operation = json.loads(row["payload"]), row["operation"]
        rejection = None
        check()
        if operation == "create":
            spec = payload.get("spec", payload)
            if self.before_create is not None:
                self.before_create(row["owner"], row["branch_id"], spec)
            options = ({"initial_job_deliveries": payload["initial_job_deliveries"]}
                       if payload.get("initial_job_deliveries") else {})
            if payload.get("initial_context_refresh"):
                options["initial_context_refresh"] = True
            snapshot = self._create(row, spec, options, check)
            if snapshot is None:
                return
        elif operation == "input":
            snapshot, rejection = self._input(row, payload, check)
        elif operation == "tool_result":
            snapshot = self.gateway.tool_result(row["run_id"], payload, row["command_id"])
        else:
            if operation == "resume":
                from ..support_tool_errors import prepare_resume
                prepare_resume(self.path, row["run_id"], row["command_id"])
                check()
            snapshot = self.gateway.control(row["run_id"], operation, row["command_id"])
        check()
        if operation == "resume":
            from ..support_tool_errors import complete_resume
            complete_resume(self.path, row["run_id"], row["command_id"])
        with transaction(self.path, write=True, owner=("auxiliary-run", row["run_id"])) as db:
            self._snapshot(db, row["run_id"], snapshot)
            if operation == "input":
                saved = db.execute("SELECT observations FROM auxiliary_runs WHERE run_id=:run",
                                   {"run": row["run_id"]}).fetchone()
                observations = json.loads(saved[0])
                observations.setdefault("input_receipts", {})[row["command_id"]] = rejection or {"status": "accepted"}
                self._observations(db, row["run_id"], observations)
            db.execute("UPDATE auxiliary_commands SET delivered=1 WHERE command_id=:command_id",
                       {"command_id": row["command_id"]})

    def _create(self, row, spec, options, check):
        try:
            return self.gateway.create(spec, row["command_id"], **options)
        except HarnessError as error:
            if error.status != 400 or error.error.get("code") != "invalid_request":
                raise
            try:
                snapshot = self.gateway.get(row["run_id"])
            except HarnessError as lookup:
                if lookup.status != 404:
                    raise
            else:
                expected = {key: metadata(spec).get(key) for key in ("run_id", "scope", "domain")}
                actual = {key: metadata(snapshot["spec"]).get(key) for key in expected}
                if actual != expected:
                    raise Conflict("The existing Run belongs to another auxiliary task") from error
                return snapshot
            if self._cancel_pending(row, check):
                return None
            check()
            with transaction(self.path, write=True, owner=("auxiliary-run", row["run_id"])) as db:
                binding = db.execute("SELECT snapshot,observations FROM auxiliary_runs WHERE run_id=:run",
                                     {"run": row["run_id"]}).fetchone()
                if binding["snapshot"] is not None:
                    raise
                observations = json.loads(binding["observations"])
                observations["rejected_before_create"] = {"command_id": row["command_id"],
                    "error": {"code": "preparation_rejected", "message": str(error), "retryable": False}}
                self._observations(db, row["run_id"], observations)
                self._settle_rejected(db, row)
            return None

    def _settle_rejected(self, db, row):
        values = {"owner": row["owner"], "branch": row["branch_id"], "run": row["run_id"]}
        binding = db.execute("SELECT snapshot,observations FROM auxiliary_runs WHERE run_id=:run", values).fetchone()
        observations = json.loads(binding["observations"])
        if binding["snapshot"] is not None or not observations.get("rejected_before_create"):
            raise Conflict("The auxiliary preparation outcome changed")
        inputs = db.execute("""SELECT command_id,payload FROM auxiliary_commands
            WHERE owner=:owner AND branch_id=:branch AND operation='input' AND delivered=0""", values).fetchall()
        for command in inputs:
            observations.setdefault("input_receipts", {})[command["command_id"]] = {
                "message_id": json.loads(command["payload"])["message_id"], "status": "not_received",
                "message": "The prepared Run was not created; the input remains saved with this task."}
        if inputs:
            self._observations(db, row["run_id"], observations)
        db.execute("""UPDATE auxiliary_commands SET delivered=1 WHERE owner=:owner AND branch_id=:branch
            AND operation!='trace_export' AND delivered=0""", values)

    def _input(self, row, payload, check):
        with transaction(self.path) as db:
            saved = db.execute("SELECT observations FROM auxiliary_runs WHERE run_id=:run",
                               {"run": row["run_id"]}).fetchone()
            wire_id = json.loads(saved[0]).get("input_wire_ids", {}).get(row["command_id"])
        wire = {**payload, "message_id": wire_id} if wire_id else payload
        while True:
            try:
                return self.gateway.input(row["run_id"], wire, row["command_id"]), None
            except HarnessError as error:
                if error.status != 409:
                    raise
                detail = str(error)
                scoped = input_for_run(payload, row["run_id"])
                if "message_id already has a different payload" in detail and scoped != wire:
                    # A rejected legacy broadcast has no accepted receipt for
                    # this target. Freeze its target-specific wire before retry.
                    with transaction(self.path, write=True, owner=("auxiliary-run", row["run_id"])) as db:
                        saved = db.execute("SELECT observations FROM auxiliary_runs WHERE run_id=:run",
                                           {"run": row["run_id"]}).fetchone()
                        observations = json.loads(saved[0])
                        observations.setdefault("input_wire_ids", {})[row["command_id"]] = scoped["message_id"]
                        self._observations(db, row["run_id"], observations)
                    wire = scoped
                    check()
                    continue
                if "terminal Run cannot receive new input" not in detail:
                    raise
                actual = self.gateway.get(row["run_id"])
                if actual["status"] not in TERMINAL:
                    raise
                return actual, {"message_id": payload["message_id"], "status": "not_received",
                                "run_status": actual["status"], "message": detail}

    def _cancel_pending(self, pending, check):
        values = {"owner": pending["owner"], "branch": pending["branch_id"]}
        with transaction(self.path) as db:
            cancel = db.execute("""SELECT command_id,ordinal FROM auxiliary_commands
                WHERE owner=:owner AND branch_id=:branch AND operation='cancel' AND delivered=0
                ORDER BY ordinal LIMIT 1""", values).fetchone()
            if cancel is None:
                return False
            binding = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner AND branch_id=:branch", values).fetchone()
            creating = db.execute("""SELECT 1 FROM auxiliary_commands WHERE owner=:owner AND branch_id=:branch
                AND operation='create' AND delivered=0""", values).fetchone()
        observations = json.loads(binding["observations"])
        snapshot = None
        if not (binding["snapshot"] is None and observations.get("cancelled_before_create")):
            try:
                snapshot = self.gateway.get(binding["run_id"])
            except Exception as error:
                missing = isinstance(error, KeyError) or getattr(error, "status", None) == 404
                if not missing or not creating or binding["snapshot"] is not None:
                    raise
            if snapshot is not None and snapshot["status"] not in TERMINAL:
                check()
                snapshot = self.gateway.control(binding["run_id"], "cancel", cancel["command_id"])
        check()
        with transaction(self.path, write=True, owner=("auxiliary-run", binding["run_id"])) as db:
            if snapshot is not None:
                self._snapshot(db, binding["run_id"], snapshot)
            else:
                observations.setdefault("cancelled_before_create", {"command_id": cancel["command_id"],
                    "run_id": binding["run_id"], "reason": "Harness confirmed the reserved Run was not created"})
                self._observations(db, binding["run_id"], observations)
            pending_inputs = db.execute("""SELECT command_id FROM auxiliary_commands
                WHERE owner=:owner AND branch_id=:branch AND operation='input' AND delivered=0
                  AND ordinal<=:through""", {**values, "through": cancel["ordinal"]}).fetchall()
            if pending_inputs:
                current = db.execute("SELECT observations FROM auxiliary_runs WHERE run_id=:run",
                                     {"run": binding["run_id"]}).fetchone()
                observations = json.loads(current[0])
                for pending_input in pending_inputs:
                    observations.setdefault("input_receipts", {})[pending_input["command_id"]] = {
                        "status": "superseded", "message": "Cancellation stopped this delivery; native acceptance is not confirmed."}
                self._observations(db, binding["run_id"], observations)
            # Preserve the original requests; cancellation supersedes undispatched
            # create/input/tool commands without claiming their native execution.
            db.execute("""UPDATE auxiliary_commands SET delivered=1 WHERE owner=:owner AND branch_id=:branch
                AND ordinal<=:through AND operation!='trace_export'""", {**values, "through": cancel["ordinal"]})
        return True

    def refresh(self, owner: str, *, on_snapshot=None, observation_key=None) -> dict[str, dict]:
        self.flush(owner)
        unchanged_waits = {}
        observer = (observation_key if observation_key is not None else "callback") if on_snapshot is not None else None
        with transaction(self.path) as db:
            rows = db.execute(f"""SELECT branch_id,run_id,cursor,control_data FROM auxiliary_runs
                WHERE owner=:owner AND snapshot IS NOT NULL AND {pending_binding(db.dialect)} ORDER BY rowid""",
                {"owner": owner}).fetchall()
        for row in rows:
            control = json.loads(row["control_data"])
            observed = control.get("observed")
            if (observed and observed["status"] == "waiting" and observed["waiting_reason"] == "model_error"
                    and observed.get("observer") == observer
                    and row["cursor"] >= observed["last_event_seq"]):
                state = self.gateway.state(row["run_id"])
                if state["run_id"] != row["run_id"]:
                    raise ValueError("Harness returned state for a different Run")
                if (all(state.get(key) == observed[key] for key in
                        ("revision", "last_event_seq", "stream_after_seq", "status", "waiting_reason"))
                        and not self.gateway.pending_tools(row["run_id"])):
                    unchanged_waits[row["run_id"]] = state
                    continue
            snapshot = self.gateway.get(row["run_id"])
            if on_snapshot is not None:
                # A final cursor acknowledges the owner's delivery as well as
                # its native events. Failed delivery remains ordinary pending work.
                on_snapshot(row["branch_id"], snapshot)
            after = row["cursor"]
            while True:
                events = self.gateway.events(row["run_id"], after)
                with transaction(self.path, write=True, owner=("auxiliary-run", row["run_id"])) as db:
                    current = db.execute("SELECT cursor,observations FROM auxiliary_runs WHERE run_id=:run_id",
                                         {"run_id": row["run_id"]}).fetchone()
                    observations = json.loads(current["observations"])
                    cursor = current["cursor"]
                    for event in sorted(events, key=lambda item: item["seq"]):
                        if event["run_id"] != row["run_id"]:
                            raise ValueError("Harness returned events for a different Run")
                        if event["seq"] <= cursor:
                            continue
                        data = event["data"]
                        if event["kind"] == "tool_completed":
                            result = data.get("result", data)
                            key = result.get("tool_call_id", str(event["seq"]))
                            observations["tools"][key] = result
                        elif event["kind"] == "usage_recorded":
                            key = str(data.get("attempt_id", data.get("turn_id", event["seq"])))
                            observations["usage"][key] = data.get("usage", {})
                        cursor = event["seq"]
                    observed = {key: snapshot.get(key) for key in
                                ("revision", "last_event_seq", "stream_after_seq", "status", "waiting_reason")}
                    observed["observer"] = observer
                    self._snapshot(db, row["run_id"], snapshot,
                                   observed=observed if cursor >= snapshot["last_event_seq"] else None)
                    if cursor != current["cursor"]:
                        self._observations(db, row["run_id"], observations, cursor=cursor)
                if cursor >= snapshot["last_event_seq"] or cursor <= after:
                    break
                after = cursor
        return unchanged_waits

    def command(self, owner: str, operation: str, payload: dict, command_id: str,
                branch_id: str | None = None) -> None:
        with transaction(self.path, write=True, owner=("auxiliary-owner", owner)) as db:
            rows = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid", {"owner": owner}).fetchall()
            selected = [row for row in rows if branch_id is None or row["branch_id"] == branch_id]
            if not selected:
                raise KeyError(branch_id or owner)
            recipients = 0
            for row in selected:
                identity = "aux-" + digest([owner, row["branch_id"], command_id])
                if db.execute("SELECT 1 FROM auxiliary_commands WHERE command_id=:command_id", {"command_id": identity}).fetchone():
                    self.enqueue(db, owner, row["branch_id"], operation, payload, command_id)
                    recipients += 1
                    continue
                snapshot = metadata(json.loads(row["snapshot"])) if row["snapshot"] else {}
                observations = json.loads(row["observations"])
                uncreated = not snapshot and (observations.get("cancelled_before_create") or observations.get("rejected_before_create"))
                if snapshot.get("status") in TERMINAL or uncreated:
                    if operation in {"pause", "resume", "cancel"} or branch_id is None:
                        continue
                    raise Conflict("a terminal Run cannot receive new input or tool results")
                self.enqueue(db, owner, row["branch_id"], operation, payload, command_id)
                recipients += 1
            if not recipients and operation in {"input", "tool_result"}:
                raise Conflict("no unfinished Run can receive this new input or tool result")
        self.flush(owner)


def usage_sum(values: list[dict]) -> dict:
    if not values:
        return {}
    return {key: sum(item[key] for item in values)
            for key in ("input_tokens", "output_tokens", "total_tokens")
            if all(isinstance(item.get(key), int) and not isinstance(item[key], bool) for item in values)}


def project_run(row: dict) -> dict:
    snapshot = metadata(json.loads(row["snapshot"])) if row["snapshot"] else {}
    observations = json.loads(row["observations"])
    error = snapshot.get("error")
    if error is None and observations.get("tool_errors") and snapshot:
        from aros_research.external_tools import pending_tools
        from aros_research.support_tool_errors import call_blockers
        blocked = call_blockers(snapshot, observations["tool_errors"], pending_tools(snapshot))
        error = blocked[0]["error"] if blocked else None
    cancelled = not snapshot and observations.get("cancelled_before_create")
    rejected = not snapshot and observations.get("rejected_before_create")
    uncreated = cancelled or rejected
    result = snapshot.get("result") or {}
    content = result.get("content", [])
    if not content:
        content = [block for message in snapshot.get("messages", [])
                   if message["role"] == "assistant" for block in message.get("content", [])]
    tools = list(observations["tools"].values())
    assets = list(result.get("assets", []))
    for tool in tools:
        for asset in tool.get("assets", []):
            if asset not in assets:
                assets.append(asset)
    usage = usage_sum(list(observations["usage"].values()))
    if not observations["usage"]:
        usage = result.get("usage", {})
    return {"run_id": None if uncreated else row["run_id"],
            "status": "cancelled" if cancelled else "failed" if rejected else snapshot.get("status", "pending"),
            **({"planned_run_id": row["run_id"], "native_created": False} if uncreated else {}),
            "revision": snapshot.get("revision", 0), "event_cursor": row["cursor"],
            "events_complete": bool(uncreated) or bool(snapshot) and row["cursor"] >= snapshot["last_event_seq"],
            "content": content, "assets": assets, "tool_results": tools,
            "usage": usage, "messages": snapshot.get("messages", []),
            "error": {"code": "cancelled_before_create", **cancelled} if cancelled else rejected["error"] if rejected else error,
            "waiting_reason": snapshot.get("waiting_reason"),
            "partial": snapshot.get("status") != "completed"}
