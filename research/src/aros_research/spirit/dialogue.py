"""SessionSpirit and native-message dialogue branches over the shared Harness."""
from __future__ import annotations

import json
from copy import deepcopy

from aros_research.context.compiler import branch_prefix, native_observations, text_message
from aros_research.context.meta_trace import result_text
from aros_research.core.store import encode, identity, now
from aros_research.human_identity import message_author
from aros_research.ttcs import NotReady
from .finalization import response_contract
from .observations import project as project_observations


class NativeBranchUnavailable(NotReady):
    def __init__(self, reason):
        self.reason = reason
        super().__init__(f"Main native context is unavailable for a new branch: {reason}")


class DialoguePreparationChanged(NotReady):
    """The pending dialogue needs a newer source snapshot before publication."""


def _require_branch_context(service, run_id, snapshot):
    from aros_research.continuation import CONTEXT_REASONS
    if snapshot["status"] in {"completed", "failed", "cancelled"}:
        raise NativeBranchUnavailable("terminal")
    if snapshot["status"] == "cancelling":
        raise NativeBranchUnavailable("closing")
    if snapshot.get("waiting_reason") in CONTEXT_REASONS and snapshot["status"] in {"waiting", "paused"}:
        raise NativeBranchUnavailable(snapshot["waiting_reason"])
    active = service.store.one("""SELECT state FROM research_context_requests
        WHERE run_id=:run AND state IN ('pending','organizing','resume_pending') LIMIT 1""", {"run": run_id})
    if active:
        raise NativeBranchUnavailable("context_" + active["state"])


def control_epoch(service, session_id):
    return service.db.execute("SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session AND kind IN ('pause','resume','cancel')", {"session": session_id}).fetchone()[0]


def association(service, run_id):
    row = service.store.require("research_runs", run_id)
    return {key: row[key] for key in ("id", "session_id", "step_id", "actor", "kind", "parent_run_id", "status")}


def _existing_dialogue(service, request, command_id, input_id, *, actor, kind, operation):
    saved = service.store.replay(command_id, operation, request)
    if saved:
        return saved["id"]
    session_id, task = request["session_id"], request["task"]
    service.lifecycle.ensure_active("session", session_id)
    if service.store.require("research_sessions", session_id)["cancelled"]:
        raise ValueError("Session is cancelled")
    source = request.get("source_run_id")
    source_filter = " AND parent_run_id=:source" if source else ""
    current = service.store.one(f"""SELECT id FROM research_runs WHERE session_id=:session AND kind=:kind AND actor=:actor
        AND consumed=0 AND status NOT IN ('completed','failed','cancelled'){source_filter} ORDER BY created_at DESC LIMIT 1""",
        {"session": session_id, "kind": kind, "actor": actor, **({"source": source} if source else {})})
    if current:
        if task:
            human_id = request.get("source_message_id")
            delivered = service.store.one("SELECT seq FROM research_outbox WHERE command_id=:command",
                {"command": f"input:{current['id']}:{human_id}"}) if human_id else None
            if delivered is None:
                incoming = text_message(input_id, "user", task)
                if human_id:
                    from aros_research.context.compiler import conversation_message
                    from aros_research.core.service import decoded
                    spec = service.store.one("SELECT spec FROM research_runs WHERE id=:id", {"id": current["id"]})
                    incoming = conversation_message(decoded(service.store.require("research_messages", human_id), "content"),
                                                    tools=json.loads(spec["spec"]).get("tools"))
                    incoming["message_id"] = input_id
                service.store.enqueue(session_id, current["id"], "input", incoming, f"input:{current['id']}:{input_id}")
        service.store.remember(command_id, operation, request, {"id": current["id"]})
        return current["id"]


def spirit(service, session_id, task="", *, command_id=None, input_id=None, source_run_id=None, source_message_id=None):
    return _dialogue_run(service, session_id, task, actor="SessionSpirit", kind="spirit",
                         command_id=command_id, input_id=input_id, source_run_id=source_run_id, source_message_id=source_message_id)


def main_dialogue(service, session_id, actor, task, *, command_id=None, input_id=None, source_run_id=None, source_message_id=None):
    from aros_research.context import ROLES
    if actor not in ROLES:
        raise ValueError("A directed Core dialogue needs an actual Core role")
    return _dialogue_run(service, session_id, task, actor=actor, kind="dialogue",
                         command_id=command_id, input_id=input_id, source_run_id=source_run_id, source_message_id=source_message_id)


def _terminal_prefix(service, session_id, source_run_id, actor):
    from aros_research.core.service import TERMINAL
    source = service.store.require("research_runs", source_run_id)
    if (source["session_id"] != session_id or source["actor"] != actor
            or source["kind"] not in {"core", "spirit", "dialogue", "branch"}):
        raise ValueError("Continue an actual Main of this actor in the same Session")
    if source["status"] not in TERMINAL or not source["consumed"]:
        raise NotReady("The source Main must be terminal and consumed before direct dialogue")
    captured = capture_snapshot(service, source_run_id)
    messages, boundary = branch_prefix(captured["snapshot"])
    reference = {"id": captured["id"], "run_id": source_run_id,
                 "revision": captured["revision"], "prefix_length": boundary}
    return captured["snapshot"], messages, reference, source["step_id"]


def _inherited_prompt_files(service, run_id):
    from aros_research.core.service import decoded
    while run_id:
        context = decoded(service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run",
                                            {"run": run_id}), "checkpoint")
        if context and context["checkpoint"].get("prompt_files") is not None:
            return context["checkpoint"]["prompt_files"]
        run_id = service.store.require("research_runs", run_id)["parent_run_id"]


def _source_context(service, run_id):
    from aros_research.core.service import decoded
    saved = decoded(service.store.one("""SELECT COALESCE(c.checkpoint,t.checkpoint) AS checkpoint
        FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id
        LEFT JOIN research_steps t ON t.id=r.step_id AND r.kind='core'
        WHERE r.id=:run""", {"run": run_id}), "checkpoint")
    return (saved or {}).get("checkpoint") or {}


def _goal_update(service, session, previous, messages):
    """Append a changed goal without altering the native context that preceded it."""
    if (previous.get("goal_revision") == session["goal_revision"]
            and previous.get("goal") == session["goal"]):
        return {}
    from aros_research.core.service import decoded
    latest = decoded(service.store.one("""SELECT id,content FROM research_messages
        WHERE session_id=:session AND kind='goal_revision' ORDER BY seq DESC LIMIT 1""",
        {"session": session["id"]}), "content")
    if latest and latest["content"] == [{"type": "text", "text": session["goal"]}]:
        # Only a retained original or its actual live-delivery representation
        # establishes coverage; a pending outbox entry does not.
        if any(item["role"] == "user"
               and (item["message_id"] == latest["id"] or item["message_id"].startswith(latest["id"] + ":"))
               and all(block in item["content"] for block in latest["content"]) for item in messages):
            return {}
    goal = service.store.one("""SELECT g.reason,g.source_message_id,m.actor FROM research_goals g
        LEFT JOIN research_messages m ON m.id=g.source_message_id
        WHERE g.session_id=:session AND g.revision=:revision""",
        {"session": session["id"], "revision": session["goal_revision"]})
    return {"goal": session["goal"], "goal_revision": session["goal_revision"],
            "goal_source": {**goal, "actor": goal["actor"] or "human"}}


def _dialogue_source(service, session, actor, kind, parent):
    from aros_research.context.conversation import select_conversation
    from aros_research.core.models import resolve

    source = service.admission_context_source(session)
    source.pop("pending_human_message_ids")
    source["conversation"] = select_conversation(session, actor)
    source["model"] = resolve(service, session["id"], actor, mode=None if kind == "dialogue" else session["mode"])
    source["control_epoch"] = control_epoch(service, session["id"])
    source["runs"] = service.store.all("""SELECT r.id,r.revision,r.status,r.consumed FROM research_runs r
        LEFT JOIN research_steps s ON s.id=r.step_id
        WHERE r.session_id=:session AND (r.id=:parent OR (r.kind IN ('core','spirit') AND s.status='committed')
            OR (r.kind='spirit' AND r.step_id IS NULL AND r.status='completed' AND r.consumed=1))
        ORDER BY r.id""", {"session": session["id"], "parent": parent})
    return source


def _dialogue_run(service, session_id, task, *, actor, kind, command_id, input_id, source_run_id=None, source_message_id=None):
    from aros_research.core.dispatch import prepare_run
    request = dict(session_id=session_id, task=task)
    operation = "spirit" if kind == "spirit" else "main_dialogue"
    if kind == "dialogue":
        request["actor"] = actor
    if source_run_id is not None:
        request["source_run_id"] = source_run_id
    if source_message_id is not None:
        human = service.store.require("research_messages", source_message_id)
        if human["session_id"] != session_id or message_author(human) != "human":
            raise ValueError("A reply requires its original human message in this Session")
        request["source_message_id"] = source_message_id
    input_id = input_id or identity("spirit_input")
    with service.store.transaction(session_id, command_id=command_id):
        run_id = _existing_dialogue(service, request, command_id, input_id, actor=actor, kind=kind, operation=operation)
    if run_id:
        return association(service, run_id)
    native = _terminal_prefix(service, session_id, source_run_id, actor) if source_run_id else None
    shared = service.read_shared_context(session_id, task=task) if native is None else None
    if native is not None:
        from aros_research.instruction_files import refresh
        instruction_files = refresh(service, session_id)
    from aros_research.job_results import pending
    core = service.store.one("""SELECT id FROM research_runs WHERE session_id=:session AND kind='core'
        AND status NOT IN ('completed','failed','cancelled') LIMIT 1""", {"session": session_id})
    initial_jobs = [] if core else pending(service, session_id)
    with service.db.transaction():
        session = service.context_state(session_id)
        source = _dialogue_source(service, session, actor, kind, source_run_id)
        step = None
        purpose = "dialogue"
        if (kind == "spirit" and not session["steps"]
                and not service.store.one("""SELECT seq FROM research_events
                    WHERE session_id=:session AND kind='step_prepared' LIMIT 1""",
                    {"session": session_id})):
            purpose = "initial_dialogue"
        if native is None:
            messages, checkpoint = service.compile_context(session, actor=actor, shared_snapshot=shared,
                                                           kind=kind, purpose=purpose)
        else:
            snapshot, messages, reference, source_step_id = native
            if kind == "dialogue" and source_step_id:
                step = service.store.require("research_steps", source_step_id)
            session = {**session, "tools": deepcopy(snapshot["spec"].get("tools", []))}
            from aros_research.core.instructions import read
            instructions = read(service, session_id,
                target="spirit" if actor == "SessionSpirit" else "core")
            checkpoint = {"schema": "research-context.v1", "session_id": session_id,
                          "actor": actor, "purpose": purpose, "source_run_snapshot": reference,
                          "goal": session["goal"], "goal_revision": session["goal_revision"],
                          "instructions": instructions, "instruction_files": instruction_files}
            previous = _source_context(service, source_run_id)
            retained_ids = {message["message_id"] for message in messages}
            if previous:
                checkpoint["derived_message_ids"] = [identifier for identifier in previous.get("derived_message_ids", [])
                                                      if identifier in retained_ids]
            from .continuity import append_human_inputs
            append_human_inputs(service, session, source_run_id, messages, actor=actor)
            updates = _goal_update(service, session, previous, messages)
            previous_instructions = previous.get("instructions") or {}
            if any(previous_instructions.get(key) != instructions[key] for key in ("target", "revision", "content")):
                updates["instructions"] = instructions["content"]
            messages.append(text_message(identity("dialogue-source"), "user",
                "Continue the human conversation from the saved Main context above. "
                "Its operations are historical evidence, not requests to execute again. "
                "The source Run ended; that does not establish a committed research Step. "
                "Any messages after the closed tool boundary remain in the exact source snapshot "
                "and are not replayed in this dialogue. Saved guidance remains active unless updated below; "
                "differing instruction files are retained for reconciliation.\n" + encode({
                    **updates,
                    **({"error": snapshot["error"]} if snapshot.get("error") else {}),
                    **({"instruction_conflicts": [{key: item[key] for key in
                        ("target", "path", "file_content", "version_content") if key in item}
                        for item in instruction_files if item["status"] == "conflict"]}
                       if any(item["status"] == "conflict" for item in instruction_files) else {}),
                    "read": {"action": "read", "ref": {
                        "kind": "native_observation", "run_id": reference["run_id"],
                        "snapshot_id": reference["id"], "revision": reference["revision"]}}})))
        if kind == "dialogue":
            scope = text_message(identity("main-dialogue-scope") if native else "main-dialogue-scope",
                "user" if native else "system",
                f"# Current Run scope: independent dialogue with {actor}\n"
                f"You are {actor}, with the role and research methods specified above, not SessionSpirit. "
                "Apply that role to the human's directed question using the shared Session evidence, "
                "conversation, artifacts and available tools. This Run is not a research Step; "
                "the Core Step completion and research handoff instructions above do not apply here. "
                "Communicate findings directly and use active for consequential human decisions. "
                + response_contract(actor) + " When the human explicitly asks to start or continue research, "
                "use the session tool; it uses the current human input supplied to this Run by default. "
                "Supply source_message_id to refer to another instruction, or decision_id to use an answered decision. "
                "A prose promise does not schedule research. Discussion alone is not approval. "
                "Without a human basis, ask persistently through active. Do not independently "
                "choose a new research purpose or start a research portfolio.")
            if native is None:
                messages.insert(1, scope)
            else:
                messages.append(scope)
            checkpoint["purpose"] = "dialogue"
        elif native is not None:
            from .memory_feedback import append_current
            inherited_files = _inherited_prompt_files(service, source_run_id)
            if inherited_files is not None:
                loader = service.compiler.loader
                loaded = {item["path"] for item in inherited_files}
                missing = [name for name in loader.files(session["mode"], actor, "Explore", purpose=purpose)
                           if name not in loaded]
                if missing:
                    messages.append(text_message(identity("spirit-methods"), "user",
                        "Spirit research methods for the current participation:\n\n"
                        + "\n\n".join(loader.prompts[name] for name in missing)))
                checkpoint["prompt_files"] = inherited_files + loader.manifest(missing)
            checkpoint["spirit_memory"] = append_current(service, session_id, messages, tools=session["tools"])
            messages.append(text_message(identity("spirit-dialogue-scope"), "user",
                "Current Run scope: continue as SessionSpirit in direct dialogue with the human. "
                "The preceding Run ended; its closing instructions applied to that Run, not this one. "
                "The ongoing research preparation or discussion is not finished merely because a Run closed. "
                "Address the current human question using the saved evidence and tools; do not repeat "
                "completed operations. This is ordinary Spirit participation, not a repetition of any "
                "terminal completion review in the source context. "
                + response_contract(actor)))
        if source_message_id is not None:
            checkpoint["source_message_id"] = source_message_id
        elif (kind == "spirit" and not task and not source_run_id
              and not service.store.one("""SELECT id FROM research_runs WHERE session_id=:session
                  AND kind IN ('core','spirit','dialogue','branch') LIMIT 1""", {"session": session_id})):
            original = service.store.one("""SELECT id FROM research_messages WHERE session_id=:session
                AND actor='human' AND kind='original_goal' ORDER BY seq LIMIT 1""", {"session": session_id})
            if original:
                checkpoint["source_message_id"] = original["id"]
        checkpoint["messages"] = deepcopy(messages)
        from aros_research.context.compiler import digest
        checkpoint["content_sha256"] = digest(messages)
        current_task = task or "Address the latest human input in this Session."
        if kind == "spirit":
            scope = (
                "Current work: Step 0 research preparation with the human. The Session goal is the "
                "research to align. For an initial goal, discuss your understanding and proposed "
                "scope and route; for a follow-up, answer the current question or act on the agreed decision."
                if checkpoint["purpose"] == "initial_dialogue" else
                "Current work: ongoing Spirit dialogue. Use the Session goal and research so far "
                "as context to address the human's current request below.")
            current_task = scope + "\n\n" + current_task
        messages.append(text_message(input_id, "user", current_task))
        if source_message_id is not None:
            checkpoint.setdefault("derived_message_ids", []).append(input_id)
            checkpoint["messages"] = deepcopy(messages)
            checkpoint["content_sha256"] = digest(messages)
        checkpoint_json = encode(checkpoint)
        # A covered human message can become pending during compilation.
        # Reuse the prepared context when that input is already visible.
        omitted = set()
        if native is None:
            omitted = {row["id"] for row in source["conversation"] if row["actor"] == "human"}
            omitted.difference_update(session["pending_human_message_ids"], checkpoint["conversation_message_ids"])
    with service.store.transaction(session_id, command_id=command_id):
        run_id = _existing_dialogue(service, request, command_id, input_id, actor=actor, kind=kind, operation=operation)
        if not run_id:
            session = service.context_state(session_id)
            if (omitted.intersection(session["pending_human_message_ids"])
                    or _dialogue_source(service, session, actor, kind, source_run_id) != source):
                raise DialoguePreparationChanged("Session changed during dialogue preparation; retry with the current context")
            if native is not None:
                session = {**session, "tools": deepcopy(native[0]["spec"].get("tools", []))}
            run = prepare_run(service, session, actor=actor, kind=kind, messages=messages,
                              step=step, parent=source_run_id, initial_job_deliveries=initial_jobs)
            run_id = run["id"]
            service.store.save_run_context(run_id, checkpoint, serialized=checkpoint_json)
            service.store.remember(command_id, operation, request, {"id": run_id})
    return association(service, run_id)


def consume_dialogue(service, run_id):
    """Return True for an independent Main dialogue, never committing a Step."""
    from aros_research.context.meta_trace import output_object
    from aros_research.core.service import TERMINAL, decoded
    run = decoded(service.store.require("research_runs", run_id), "snapshot")
    if run["kind"] != "dialogue":
        return False
    if run["consumed"] or run["status"] not in TERMINAL:
        return True
    snapshot = run["snapshot"]
    from .response_recovery import failure_record, observation_prefix, publications, recover, response_marker
    actual = native_observations(snapshot, prefix=observation_prefix(service, run_id))
    publication_run = {**run, "snapshot": {**snapshot, "messages": actual}}
    output = result_text(publication_run["snapshot"])
    response_error = None
    try:
        obj = output_object(output)
    except ValueError as error:
        obj = {}
        if response_marker(output):
            response_error = error
    if run["status"] == "completed" and obj.get("Method") == "Research-Decision":
        service.request_decision(run["session_id"], obj.get("question", ""), obj.get("options", []),
            actor=run["actor"], questions=obj.get("questions"),
            run_id=run_id, command_id=f"result-decision:{run_id}")
    with service.store.transaction(run["session_id"]):
        if service.store.require("research_runs", run_id)["consumed"]:
            return True
        if run["status"] == "completed" and obj.get("Method") != "Research-Decision":
            if response_error is not None:
                disposition = recover(service, run, response_error)
                if not disposition:
                    return True
                if disposition in {"continued", "cancelled"}:
                    obj = None
                elif disposition == "published":
                    obj = {"Method": "Main-Response", "published_message_id": publications(service, run)[-1]["id"], "message": ""}
                else:
                    obj = failure_record(run)
            if obj is not None:
                from .publication import publish_result
                mid, created = publish_result(service, publication_run, obj, fallback=output)
                observations = {"run_id": run_id, "revision": snapshot["revision"],
                                "messages": actual, "result": snapshot.get("result")}
                if mid:
                    service._deliver_message(mid, source_run_id=run_id, observations=observations, reuse=not created)
        from aros_research.trace_files import enqueue_run
        enqueue_run(service, run)
        service.db.execute("UPDATE research_runs SET consumed=1 WHERE id=:id", {"id": run_id})
        service.store.event(run["session_id"], "run_consumed", {"run_id": run_id, "kind": "dialogue"})
    return True


def capture_snapshot(service, run_id):
    from aros_research.core.dispatch import observe
    from aros_research.core.service import decoded
    run = service.store.require("research_runs", run_id)
    if run["status"] == "pending_create":
        snapshot = {"spec": decoded(run, "spec")["spec"], "messages": decoded(run, "spec")["spec"]["messages"], "revision": 0, "status": "ready"}
    else:
        snapshot = service.gateway.get(run_id)
        observe(service, snapshot)
    with service.store.transaction(run["session_id"]):
        old = service.store.one("SELECT * FROM research_native_snapshots WHERE run_id=:run AND revision=:revision", {"run": run_id, "revision": snapshot["revision"]})
        if old:
            return decoded(old, "snapshot")
        ident = identity("native")
        service.db.execute("""INSERT INTO research_native_snapshots(id,session_id,run_id,revision,snapshot,created_at)
            VALUES(:id,:session,:run,:revision,:snapshot,:created)""",
            {"id": ident, "session": run["session_id"], "run": run_id, "revision": snapshot["revision"],
             "snapshot": encode(snapshot), "created": now()})
        return decoded(service.store.require("research_native_snapshots", ident), "snapshot")


def branch(service, session_id, run_id, prompt, *, command_id=None, input_id=None, source_message_id=None):
    from aros_research.core.dispatch import prepare_run
    from aros_research.core.service import decoded, nonempty
    nonempty(prompt, "branch prompt")
    request = dict(session_id=session_id, run_id=run_id, prompt=prompt)
    saved = service.store.replay(command_id, "branch", request)
    if saved:
        return service.store.require("research_branches", saved["id"])
    source = service.store.require("research_runs", run_id)
    if source["session_id"] != session_id or source["kind"] not in {"core", "spirit", "dialogue"}:
        raise ValueError("Branch source must be a Main Run in this Session")
    captured = capture_snapshot(service, run_id)
    _require_branch_context(service, run_id, captured["snapshot"])
    prefix, boundary = branch_prefix(captured["snapshot"])
    with service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "branch", request)
        if saved:
            return service.store.require("research_branches", saved["id"])
        service.lifecycle.ensure_active("session", session_id)
        session = service.context_state(session_id)
        if session["cancelled"]:
            raise ValueError("Session is cancelled")
        if session["paused"]:
            raise NativeBranchUnavailable("human_pause")
        source = decoded(service.store.require("research_runs", run_id), "snapshot")
        latest = source["snapshot"] or captured["snapshot"]
        _require_branch_context(service, run_id, latest)
        if latest.get("context_version") != captured["snapshot"].get("context_version"):
            raise NativeBranchUnavailable("context_changed")
        branch_id = identity("branch")
        epoch = control_epoch(service, session_id)
        # Only an explicit branch can acquire or inherit a Main pause.
        owns_pause = False
        if source_message_id is None:
            owns_pause = source["status"] in {"ready", "running", "waiting", "pending_create"}
            if source["status"] == "paused":
                owns_pause = service.store.one("""SELECT id FROM research_branches
                    WHERE source_run_id=:run AND owns_pause=1 AND control_epoch=:epoch LIMIT 1""",
                    {"run": run_id, "epoch": epoch}) is not None
        messages = list(prefix)
        delivered = decoded(service.store.one("""SELECT payload FROM research_outbox
            WHERE session_id=:session AND run_id=:run AND command_id=:command""",
            {"session": session_id, "run": run_id, "command": f"input:{run_id}:{source_message_id}"}), "payload") if source_message_id else None
        if delivered and any(message["message_id"] == delivered["payload"]["message_id"] for message in messages):
            prompt = "Respond to the human message already in this context:\n" + encode({"source_message_id": source_message_id})
        goal_update = _goal_update(service, session, _source_context(service, run_id), messages)
        if goal_update:
            messages.append(text_message(identity("branch-goal"), "user",
                "Current Session working goal for this exchange:\n" + encode(goal_update)))
        messages.append(text_message(input_id or identity("branch_task"), "user",
            "You are a dialogue branch of the SAME Main. Answer the human's current exchange; retain "
            "the frozen native prefix and actual tool results. The original research path retains "
            "responsibility for the full goal and may advance beyond this snapshot. Answer from "
            "the evidence available. For a correction, explain what changes. Leave research actions "
            "to the original path. Use tools to answer this exchange without duplicating its work. "
            "Do not commit a Core Step or start a Loop. Use active for consequential decisions. "
            "Return the actual findings, answer, "
            "unfinished work and artifact references. " + response_contract(source["actor"]) + "\n\n" + prompt))
        # A branch shares Spirit's scheduling domain but never owns research handoff.
        messages[-1]["provider_extensions"] = {"aros": {"observation": "dialogue_branch"}}
        if owns_pause and source["status"] != "paused":
            service.store.enqueue(session_id, run_id, "control", {"operation": "pause"}, f"branch-pause:{branch_id}")
        session["model"] = deepcopy(captured["snapshot"]["spec"]["model"])
        session["tools"] = deepcopy(captured["snapshot"]["spec"].get("tools", []))
        # A dialogue's Step reference is provenance, not Core execution ownership.
        step = service.store.require("research_steps", source["step_id"]) if source["step_id"] and source["kind"] != "dialogue" else None
        run = prepare_run(service, session, actor=source["actor"], kind="branch", messages=messages, step=step, parent=run_id,
                          parent_spec=captured["snapshot"]["spec"])
        service.db.execute("""INSERT INTO research_branches
            (id,session_id,source_run_id,snapshot_id,run_id,status,prefix_length,owns_pause,control_epoch)
            VALUES(:id,:session,:source,:snapshot,:run,'running',:prefix,:owns_pause,:epoch)""",
            {"id": branch_id, "session": session_id, "source": run_id, "snapshot": captured["id"], "run": run["id"],
             "prefix": boundary, "owns_pause": int(owns_pause), "epoch": epoch})
        service.store.remember(command_id, "branch", request, {"id": branch_id})
        service.store.event(session_id, "branch_created", {"branch_id": branch_id, "source_run_id": run_id,
                                                          "run_id": run["id"], "prefix_length": boundary})
        return service.store.require("research_branches", branch_id)


def merge_branch(service, branch_id, *, command_id=None):
    from aros_research.core.service import decoded
    request = dict(branch_id=branch_id)
    session_id = service.store.require("research_branches", branch_id)["session_id"]
    from aros_research.core.dispatch import consume
    pending = service.store.require("research_branches", branch_id)
    if not pending["receipt_message_id"]:
        consume(service, pending["run_id"])
    with service.store.transaction(session_id, command_id=command_id):
        branch = service.store.require("research_branches", branch_id)
        if branch["receipt_message_id"]:
            return decoded(service.store.require("research_messages", branch["receipt_message_id"]), "content")
        run = decoded(service.store.require("research_runs", branch["run_id"]), "snapshot", "spec")
        if run["status"] not in {"completed", "failed", "cancelled"}:
            raise ValueError("Branch still has work; it cannot be merged as completed")
        if not run["consumed"]:
            raise NotReady("Branch response correction is waiting for its existing controls or allowance")
        if service.store.one("SELECT id FROM research_decisions WHERE run_id=:run AND status='pending'", {"run": run["id"]}):
            raise ValueError("An unanswered branch decision must be resolved before merge")
        snapshot = run["snapshot"] or {}
        from .branch_context import inherited_prefix, observations as branch_observations
        prefix = inherited_prefix(service, branch)
        actual = native_observations(snapshot, prefix=prefix)
        observations = branch_observations(service, run, branch, prefix)
        source = service.store.require("research_runs", branch["source_run_id"])
        # Publication can only use this branch's output, never its inherited answer.
        # Use the complete native response even when delivery uses source references.
        publication_run = {**run, "snapshot": {**snapshot, "messages": actual}}
        human_response = result_text(publication_run["snapshot"]) or str((snapshot.get("error") or {}).get("message", "The dialogue ended without a final response; its actual observations were retained."))
        from aros_research.context.meta_trace import output_object
        from .publication import publish_result
        try:
            record = output_object(result_text(publication_run["snapshot"])) if run["status"] == "completed" else {}
        except ValueError as error:
            record = {}
            from .response_recovery import failure_record, publications, response_marker
            if response_marker(human_response):
                formal_spirit = run["actor"] == "SessionSpirit" and response_marker(human_response) == "Spirit-Response"
                published = publications(service, run, include_recovery=formal_spirit)
                record = ({"Method": "Spirit-Response" if formal_spirit else "Main-Response",
                           "published_message_id": published[-1]["id"], "message": ""}
                          if published else failure_record(run))
                if not published or formal_spirit:
                    observations["response_error"] = {"kind": "invalid_response", "message": str(error),
                                                      "unanswered": not bool(published)}
        # Store native associations as observations, never executable top-level calls.
        receipt = "Dialogue branch returned. These operations already occurred; do not replay them. "
        receipt += "The branch's instructions and response format below belong to its recorded dialogue; retain your own Run's role and response contract. "
        if source["kind"] == "core":
            receipt += "Continue the existing Core Step; use active for ongoing human communication and Meta-Trace for the Step's final handoff. "
        receipt += "This merge neither commits a Step nor authorizes research completion.\n" + encode(project_observations(observations))
        mid, created = publish_result(service, publication_run, record, fallback=human_response, kind="branch_result")
        # A terminal Main cannot receive input, but its successor still needs
        # the branch's actual observations, not only the public reply text.
        service.store.enqueue(branch["session_id"], source["id"], "input",
            text_message(mid, "user", receipt), f"branch-result:{branch_id}")
        service._deliver_message(mid, source_run_id=run["id"], observations=observations,
                                 exclude_run_ids=(source["id"],), reuse=not created)
        service.db.execute("UPDATE research_branches SET status='merged',receipt_message_id=:message WHERE id=:id", {"message": mid, "id": branch_id})
        from .branch_pause import release
        release(service, source["id"])
        service.store.event(branch["session_id"], "branch_merged", {"branch_id": branch_id, "message_id": mid})
        service.store.remember(command_id, "merge_branch", request, {"message_id": mid})
        return decoded(service.store.require("research_messages", mid), "content")


def response_to_message(service, session_id, message_id, command_id=None):
    from .replies import response_to_message as respond
    return respond(service, session_id, message_id, command_id)
