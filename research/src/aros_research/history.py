"""Historical research futures use frozen files and new execution identities."""
from contextlib import ExitStack, suppress
from copy import deepcopy
import json
from pathlib import PurePosixPath

from .client import HarnessError
from .context.meta_trace import parse_meta_trace, result_text
from .core.store import encode, identity, now, validate_session_id
from .core.session_ids import allocate_session_id
from .database import migrate
from .storage.locks import OperationBusy
from .storage.sql import json_text
from .trace_files import file_lock


def initialize(db):
    migrate(db, "research_0001")


def capture_execution_environments(service, run, step):
    """Freeze observed execution bindings, never a current environment default.

    Includes earlier attempts and associated support Runs of this Step. A job
    observed from another Run is not adopted: the execution API lists creators.
    Background receipts retain their observed status; this is not a claim that
    the process has finished or that its environment is available for a new Run.
    """
    if service.store.one("SELECT 1 FROM research_environment_snapshots WHERE step_id=:step AND run_id=:run",
                         {"step": step["id"], "run": run["id"]}):
        return
    if service.db.in_transaction:
        raise RuntimeError("Execution receipt reads must run outside the research transaction")
    read = getattr(service.gateway, "list_executions", None)
    captures = []
    for owner in service.store.all("""SELECT id,session_id,step_id,status,actor,kind FROM research_runs
        WHERE session_id=:session AND step_id=:step ORDER BY rowid""",
        {"session": run["session_id"], "step": step["id"]}):
        captured = {"source": {"session_id": owner["session_id"], "step_id": owner["step_id"], "run_id": owner["id"]},
                    "actor": owner["actor"], "kind": owner["kind"], "run_status_at_capture": owner["status"],
                    "receipts": None}
        if read is None:
            captured["unavailable"] = "execution_receipts_interface_unavailable"
        else:
            receipts, after, cursors = [], None, set()
            while True:
                page = read(owner["id"], after=after, limit=100)
                for receipt in page["receipts"]:
                    if receipt.get("run_id") != owner["id"]:
                        raise ValueError("Execution receipt belongs to a different creating Run")
                    receipts.append({key: deepcopy(receipt[key]) for key in
                        ("execution_id", "run_id", "tool_call_id", "status", "started_at", "completed_at",
                         "exit_code", "error", "backend_id", "backend_execution_id", "environment") if key in receipt})
                after = page.get("next_after")
                if after is None:
                    break
                if after in cursors:
                    raise ValueError("Execution receipt pagination repeated a cursor")
                cursors.add(after)
            captured["receipts"] = receipts
        captured["observed_at"] = now()
        captures.append(captured)
    frozen = {"schema": "research-execution-environments.v1", "captured_at": now(), "runs": captures}
    with service.store.transaction(run["session_id"]):
        service.db.execute("""INSERT INTO research_environment_snapshots(step_id,run_id,content)
            VALUES(:step,:run,:content) ON CONFLICT(step_id,run_id) DO NOTHING""",
            {"step": step["id"], "run": run["id"], "content": encode(frozen)})


def _capture_matches(checkpoint, run_id):
    # Only a Run-specific command can establish a mismatch.
    command = (checkpoint.get("workspace_capture") or {}).get("command_id", "")
    return not command.startswith("step-files:") or command == f"step-files:{run_id}"


def capture_run(service, run):
    if run["kind"] != "core" or run["status"] != "completed":
        return
    step = service.store.require("research_steps", run["step_id"])
    if step["run_id"] != run["id"] or step["status"] in {"committed", "cancelled"}:
        return
    if service._pending_decisions(run["session_id"]):
        return
    try:
        parse_meta_trace(result_text(run["snapshot"]), step_id=step["ordinal"], actor=step["role"])
    except ValueError:
        return
    capture_execution_environments(service, run, step)
    if service.store.one("SELECT step_id FROM research_workspace_snapshots WHERE step_id=:step AND run_id=:run",
                         {"step": step["id"], "run": run["id"]}):
        return
    capabilities = getattr(service.gateway, "capabilities", None)
    if capabilities is None or not capabilities().get("workspace_snapshots", False):
        return
    with service.store.transaction(run["session_id"]):
        session = service.store.require("research_sessions", run["session_id"])
        step = service.store.require("research_steps", run["step_id"])
        if step["run_id"] != run["id"] or step["status"] in {"committed", "cancelled"}:
            return
        checkpoint = json.loads(step["checkpoint"])
        if checkpoint.get("workspace_snapshot_error", {}).get("run_id") == run["id"]:
            return
        request = checkpoint.get("workspace_capture")
        if request is None or not _capture_matches(checkpoint, run["id"]):
            # Old prepared Steps may already have a Host receipt for cwd-only
            # capture. Their saved context has no Session-root declaration.
            cwd = checkpoint.get("working_directory") or session["working_directory"]
            directory = checkpoint.get("session_directory") or cwd
            request = {"relative_path": directory, "command_id": "step-files:" + run["id"],
                       "working_directory": str(PurePosixPath(cwd).relative_to(directory))}
            checkpoint["workspace_capture"] = request
            service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:id",
                               {"checkpoint": encode(checkpoint), "id": step["id"]})
    try:
        with ExitStack() as capture:
            with suppress(OperationBusy):
                capture.enter_context(file_lock(service, run["session_id"], blocking=False))
            reference = service.gateway.snapshot_workspace(request["relative_path"], request["command_id"])
    except HarnessError as exc:
        if exc.error.get("code") != "snapshot_source_changed":
            raise
        with service.store.transaction(run["session_id"]):
            step = service.store.require("research_steps", run["step_id"])
            if step["run_id"] != run["id"] or step["status"] in {"committed", "cancelled"}:
                return
            checkpoint = json.loads(step["checkpoint"])
            checkpoint["workspace_snapshot_error"] = {"run_id": run["id"], "code": exc.error["code"],
                "message": str(exc), "path": exc.error.get("details", {}).get("path")}
            service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:id",
                               {"checkpoint": encode(checkpoint), "id": step["id"]})
        return
    with service.store.transaction(run["session_id"]):
        service.db.execute("""INSERT INTO research_workspace_snapshots(step_id,run_id,reference)
            VALUES(:step,:run,:reference) ON CONFLICT(step_id,run_id) DO NOTHING""",
            {"step": step["id"], "run": run["id"], "reference": encode(reference)})
        step = service.store.require("research_steps", run["step_id"])
        checkpoint = json.loads(step["checkpoint"])
        if (step["run_id"] == run["id"] and step["status"] not in {"committed", "cancelled"}
                and checkpoint.pop("workspace_snapshot_error", None) is not None):
            service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:id",
                               {"checkpoint": encode(checkpoint), "id": step["id"]})


def snapshot_working_directory(checkpoint, reference, session_id):
    capture = checkpoint.get("workspace_capture")
    if capture is not None:
        return capture["working_directory"]
    # Earlier whole-Session captures could reach SQL before their Step commit.
    # Recover that known layout without comparing aliases to canonical paths.
    root = f"Sessions/{session_id}"
    cwd = checkpoint.get("working_directory") or checkpoint.get("session_config", {}).get("working_directory")
    if reference and reference["relative_path"] == root and cwd == root + "/workspace":
        return "workspace"
    return checkpoint.get("workspace_working_directory") or "."


def fork(service, source_session, step_id, *, command_id, max_steps=None, max_total_tokens=None,
         session_id=None, target_directory=None, model=None):
    from .loop_work import coordinate
    from .purge import ensure_not_purging
    with coordinate(service, source_session):
        accepted = service.store.one("SELECT command_id FROM research_forks WHERE command_id=:id",
                                     {"id": command_id})
        if not accepted:
            ensure_not_purging(service, "session", source_session)
        return _fork(service, source_session, step_id, command_id=command_id, max_steps=max_steps,
                     max_total_tokens=max_total_tokens, session_id=session_id,
                     target_directory=target_directory, model=model)


def _fork(service, source_session, step_id, *, command_id, max_steps=None, max_total_tokens=None,
          session_id=None, target_directory=None, model=None):
    if not command_id:
        raise ValueError("Historical forks need a stable command_id")
    step = service.store.require("research_steps", step_id)
    if step["session_id"] != source_session or step["status"] != "committed":
        raise ValueError("Select a committed Step in the source Session")
    checkpoint = json.loads(step["checkpoint"])
    reference = checkpoint.get("workspace_snapshot")
    if not reference:
        if checkpoint.get("workspace_snapshot_error", {}).get("code") == "snapshot_source_changed":
            raise ValueError("This Step's research record is saved, but files changed during capture. "
                             "No consistent workspace snapshot is available for a historical fork.")
        raise ValueError("This historical Step has no saved workspace version")
    inside = snapshot_working_directory(checkpoint, reference, source_session)
    source_root = checkpoint.get("session_directory") or checkpoint.get("session_config", {}).get("session_directory")
    captured_path = checkpoint.get("workspace_capture", {}).get("relative_path", reference["relative_path"])
    whole_session = inside != "." or (source_root is not None and captured_path == source_root)
    if ((max_steps is not None and (type(max_steps) is not int or max_steps < 1)) or
            (max_total_tokens is not None and (type(max_total_tokens) is not int or max_total_tokens < 1))):
        raise ValueError("Select positive or unspecified Step and token budgets")
    request = dict(source_session=source_session, step_id=step_id, max_steps=max_steps,
                   max_total_tokens=max_total_tokens, session_id=session_id, target_directory=target_directory, model=model)
    with service.store.transaction(owner=("fork", command_id), command_id=command_id):
        existing = service.store.one("SELECT * FROM research_forks WHERE command_id=:command", {"command": command_id})
        saved_request = json.loads(existing["request"]) if existing else {}
        resolved_target = saved_request.pop("_resolved_target_directory", None)
        resolved_cwd = saved_request.pop("_resolved_working_directory", None)
        declared_root_saved = "_resolved_session_directory" in saved_request
        resolved_root = saved_request.pop("_resolved_session_directory", None)
        if existing and encode(saved_request) != encode(request):
            raise ValueError("Fork command already identifies a different request")
        if not existing and not _capture_matches(checkpoint, step["run_id"]):
            raise ValueError("The saved files belong to an earlier Run of this Step. "
                             "Choose a Step with a matching snapshot to start a new fork.")
        destination = existing["session_id"] if existing else allocate_session_id(service.store) if session_id is None else session_id
        if not existing:
            validate_session_id(destination)
            if service.store.one("SELECT id FROM research_sessions WHERE id=:session", {"session": destination}):
                raise ValueError("Fork destination Session already exists")
            target = target_directory or (f"Sessions/{destination}" if whole_session else f"Sessions/{destination}/workspace")
            _validate_target(target)
            working_directory = str(PurePosixPath(target) / inside)
            restored_session_directory = target if whole_session else None
            _validate_target(working_directory)
            service.db.execute("""INSERT INTO research_forks(command_id,request,session_id,state)
                VALUES(:command,:request,:session,'pending')""",
                {"command": command_id, "request": encode({**request, "_resolved_target_directory": target,
                    "_resolved_working_directory": working_directory,
                    "_resolved_session_directory": restored_session_directory}), "session": destination})
        elif existing["state"] == "completed":
            return service.snapshot(destination)
        else:
            # Old pending commands may already have restored this legacy path.
            # Continue that exact side effect instead of changing its destination.
            target = resolved_target or target_directory or "Sessions/" + destination
            working_directory = resolved_cwd or target
            restored_session_directory = (resolved_root if declared_root_saved else
                target if whole_session and resolved_cwd is not None else None)
    _validate_target(target)
    restored = service.gateway.restore_workspace(reference["snapshot_id"], target, "fork-files:" + command_id)
    config = deepcopy(checkpoint["session_config"])
    selected_goal = service.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                                      {"session": source_session, "revision": checkpoint["goal_revision"]})["goal"]
    creation = service.store.one("SELECT request FROM research_commands WHERE id=:id AND operation='create_session'",
                                {"id": "fork-session:" + command_id})
    # A pre-upgrade creation may already be committed. Replay its exact request;
    # attach the saved restore root in the final fork transaction below.
    create_root = (json.loads(creation["request"]).get("session_directory") if creation else restored_session_directory)
    creation_policy = ({key: value for key, value in json.loads(creation["request"]).items() if key == "context_policy"}
                       if creation else {"context_policy": checkpoint["context_policy"]}
                       if "context_policy" in checkpoint else {})
    service.create_session(config["original_goal"], scope=config["scope"], workspace_root=config["workspace_root"],
        working_directory=working_directory, model=model or config["model"], tools=config["tools"], mode=config["mode"],
        instructions=config["instructions"], max_steps=max_steps, max_total_tokens=max_total_tokens,
        session_id=destination, command_id="fork-session:" + command_id, sync_instruction_files=False,
        **({"session_directory": create_root} if create_root else {}), **creation_policy)
    from .core.instructions import read, revise
    for instruction_target, record in checkpoint.get("session_instructions", {}).items():
        if read(service, destination, target=instruction_target)["revision"] == 0:
            revise(service, destination, target=instruction_target, content=record["content"], expected_revision=0,
                reason="Continue the selected historical Step's guidance",
                source={"kind": "historical_step", "session_id": source_session, "step_id": step_id,
                        "instruction": record}, command_id=f"fork-instructions:{command_id}:{instruction_target}")
    # The checkpoint selects the historical guidance. A differing restored
    # instruction file remains a concurrent edit, not an implicit replacement.
    from .instruction_files import restore_paths, sync
    restore_paths(service, destination, checkpoint, reference["relative_path"], target)
    sync(service, destination)
    with service.store.transaction(destination, command_id=command_id):
        job = service.store.one("SELECT state FROM research_forks WHERE command_id=:command", {"command": command_id})
        if job["state"] == "completed":
            return service.snapshot(destination)
        if restored_session_directory is not None:
            service.db.execute("UPDATE research_sessions SET session_directory=:root WHERE id=:id",
                               {"root": restored_session_directory, "id": destination})
        if selected_goal != config["original_goal"]:
            session = service.store.require("research_sessions", destination)
            service._revise_goal(session, selected_goal, "Continue the human-aligned goal at the selected historical Step", None)
        history = [dict(row) for row in service.db.execute(
            f"""SELECT id,loop_id,run_id,ordinal,role,phase,status,meta_trace,artifacts,
                {json_text(service.db.dialect, 'checkpoint', 'execution_environments')} AS execution_environments
                FROM research_steps WHERE session_id=:session AND ordinal<=:ordinal AND status='committed' ORDER BY ordinal""",
            {"session": source_session, "ordinal": step["ordinal"]})]
        for item in history:
            frozen = item.pop("execution_environments")
            if frozen is not None:
                item["execution_environments"] = json.loads(frozen)
            item.update(meta_trace=json.loads(item["meta_trace"]), artifacts=json.loads(item["artifacts"]), source_session_id=source_session)
        prior = inherited(service, source_session)
        if prior:
            history = prior["steps"] + history
        native_id = checkpoint["completed_run_snapshot"]["id"]
        native = json.loads(service.store.require("research_native_snapshots", native_id)["snapshot"])
        # The selected Main response is written later in the same commit
        # transaction than committed_at, but still belongs to this Step.
        conversation = [dict(row) for row in service.db.execute("""SELECT * FROM research_messages
            WHERE session_id=:session AND (created_at<=:committed OR (step_id=:step AND kind='response')) ORDER BY seq""",
            {"session": source_session, "committed": step["committed_at"], "step": step_id})]
        for message in conversation:
            message["content"] = json.loads(message["content"])
            message["sources"] = json.loads(message["sources"])
        if prior:
            conversation = prior.get("conversation", []) + conversation
        mind = service.store.one("SELECT * FROM research_spirit_memory WHERE session_id=:session AND created_at<=:committed ORDER BY revision DESC LIMIT 1",
                                 {"session": source_session, "committed": step["committed_at"]})
        if mind:
            mind.update(content=json.loads(mind["content"]), artifacts=json.loads(mind["artifacts"]))
        payload = {"origin": {"session_id": source_session, "step_id": step_id, "snapshot_id": reference["snapshot_id"],
                              "source_directory": reference["relative_path"], "target_directory": target,
                              "working_directory": working_directory},
                   "steps": history, "conversation": conversation, "spirit_memory": mind,
                   "goal_versions": service.store.all("SELECT * FROM research_goals WHERE session_id=:session AND revision<=:revision ORDER BY revision",
                                                       {"session": source_session, "revision": checkpoint["goal_revision"]}),
                   "checkpoint": checkpoint, "restored_files": restored}
        if prior:
            for name in ("memories", "legacy_pending_decisions", "legacy_origin"):
                if name in prior:
                    payload[name] = deepcopy(prior[name])
            if prior["origin"].get("format") == "qiushi-v08":
                # The import archive belongs to its original user-space path,
                # not the newly restored working directory or fork snapshot.
                payload["legacy_origin"] = deepcopy(prior["origin"])
        service.db.execute("""INSERT INTO research_inherited_context(session_id,payload,native)
            VALUES(:session,:payload,:native)""", {"session": destination, "payload": encode(payload), "native": encode(native)})
        from .trace_files import enqueue_step
        for source in history:
            native_step = service.store.one("SELECT id FROM research_steps WHERE id=:id AND status='committed'",
                                           {"id": source["id"]})
            if native_step:
                enqueue_step(service, native_step, target_session_id=destination)
        models = checkpoint.get("role_models", {})
        choices = deepcopy(models.get("roles", {}))
        for mode, actors in models.get("modes", {}).items():
            for actor, choice in actors.items():
                config = {"inherit": True} if choice.get("inherit") else {
                    key: deepcopy(value) for key, value in choice.items() if key != "revision"}
                choices.setdefault(actor, {"inherit": True}).setdefault("modes", {})[mode] = {**config, "revision": 1}
        if "default" in models:
            choices["default"] = {"fallback_models": models["default"].get("fallback_models", [])}
        for actor, choice in choices.items():
            config = {"inherit": True} if choice.get("inherit") else {key: value for key, value in choice.items() if key != "revision"}
            if choice.get("modes"):
                config["modes"] = choice["modes"]
            service.db.execute("""INSERT INTO research_role_models(session_id,actor,config,revision,updated_at)
                VALUES(:session,:actor,:config,1,:updated)""",
                {"session": destination, "actor": actor, "config": encode(config), "updated": now()})
        service.store.event(destination, "historical_fork", payload["origin"])
        service.db.execute("UPDATE research_forks SET state='completed' WHERE command_id=:command", {"command": command_id})
    return service.snapshot(destination)


def inherited(service, session_id, *, native=False):
    row = service.store.one("SELECT payload,native FROM research_inherited_context WHERE session_id=:session", {"session": session_id})
    if row is None:
        return None
    result = json.loads(row["payload"])
    if native:
        result["native"] = json.loads(row["native"])
    return result


def _validate_target(target):
    if not isinstance(target, str) or not target or "\x00" in target:
        raise ValueError("Fork target must be a new directory inside the user workspace")
    path = PurePosixPath(target)
    if path.is_absolute() or ".." in path.parts or "\\" in target or str(path) == ".":
        raise ValueError("Fork target must be a new directory inside the user workspace")
