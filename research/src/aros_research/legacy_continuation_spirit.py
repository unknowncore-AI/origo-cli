"""Plan stopped v08 Spirit work for the existing Harness and research owners.

This module performs no model, native command or domain write. The continuation
owner freezes the source, imports all `runs`, then commits `bindings`, messages,
reply obligations and deliveries in its existing Session transaction. `blocked`
names missing evidence; every source record remains in the frozen export.
"""
from copy import deepcopy

from .context.compiler import ContextCompiler, digest as context_digest
from .core.store import encode
from .instruction_access import main_tools
from .legacy_conversation import main_actor
from .legacy_continuation_loops import loops, step_loop
from .legacy_continuation_runs import attempts, document, ident, message, stamp
from .legacy_continuation_source import digest, exact_file
from .legacy_spirit_checkpoint import checkpoint


TERMINAL = {"completed", "cancelled", "failed"}


def _index(material):
    return {row["work_key"]: document(row["payload"]) for row in material["records"].get("spirit_work", [])}


def _current_context(material, spec, actor, *, phase="Explore", step_index=None):
    session = {"id": spec["domain"]["session_id"], "mode": material["mode"],
        "original_goal": material["original_goal"], "goal": material["goal"],
        "goal_revision": len(material["goal_versions"]), "steps": [], "conversation": [],
        "instructions": material["instructions"].get("spirit" if actor == "SessionSpirit" else "core", {}).get("content", ""),
        "spirit_memory": material.get("spirit_memory"), "model": spec["model"], "tools": spec["tools"],
        "working_directory": spec["working_directory"], "budget": {"max_steps": int(material["legacy_metadata"]["max_steps"])}}
    return ContextCompiler().compile(session, actor=actor, phase=phase, step_index=step_index)


def _operation_key(operation):
    phase = operation["phase"]
    if phase not in {"step_boundary", "alignment", "closure"}:
        raise ValueError(f"Unmapped Spirit operation phase {phase!r}")
    return f"work:{'boundary' if phase == 'step_boundary' else phase}:{operation['step_id']}"


def _source(material, work, key, saved, dialogue, operation):
    wid = saved.get("work_id")
    return {"work_key": key, "checkpoint": deepcopy(saved), "dialogue": deepcopy(dialogue),
        "operation": deepcopy(operation), "dispatch": deepcopy(dialogue.get("source_dispatch")),
        "effects": {k: deepcopy(v) for k, v in work.items()
            if wid and k.startswith(f"effect:{wid}:")},
        "events": [deepcopy(row) for row in material["records"].get("spirit_events", [])
                   if (wid and row.get("source_key", "").startswith(wid + ":"))
                   or (dialogue and row.get("source_key", "").startswith(f"dialogue:{dialogue['id']}:"))],
        "archive": f"Sessions/{material['source_session']}/session.db"}


def _branch(source, saved, dialogue, material, work):
    responder = dialogue.get("responder") or {}
    if not responder.get("main_owner") and not saved.get("branch_source"):
        return None
    origin = saved.get("branch_source")
    if not isinstance(origin, dict) or "branch_source_message_count" not in saved:
        raise ValueError("Native branch lacks branch_source or branch_source_message_count")
    owner = origin.get("owner")
    if owner == "core":
        ordinal = origin.get("step_id")
        if not any(step["ordinal"] == ordinal for step in material["steps"]):
            raise ValueError("Native Core branch source Step is missing")
        parent = ident(source, "run", ordinal)
    elif owner == "spirit":
        key = origin.get("work_key")
        if not key or not isinstance(work.get(key), dict) or not work[key]:
            raise ValueError("Native Spirit branch source work checkpoint is missing")
        parent = ident(source, "spirit-run", key)
    else:
        raise ValueError("Native branch_source.owner is missing or unsupported")
    return {"id": ident(source, "spirit-branch", dialogue["id"]), "source_run_id": parent,
            "prefix_length": saved["branch_source_message_count"] + 2,
            "source": {"branch_source": deepcopy(origin), "system_prompt": saved.get("system_prompt"),
                       "messages": deepcopy(saved["messages"][:saved["branch_source_message_count"]])}}


def _accepted_output(saved, dialogue, operation, root, material):
    if dialogue.get("source_outcome"):
        return encode(dialogue["source_outcome"]["payload"])
    if saved.get("status") == "responded" and isinstance(saved.get("output"), str) and not saved.get("pending"):
        return saved["output"]
    if dialogue and dialogue.get("status") == "completed" and isinstance(dialogue.get("spirit_text"), str):
        return dialogue["spirit_text"]
    if operation and operation.get("status") == "completed":
        if operation.get("result_path"):
            record = document(exact_file(root, operation["result_path"], material["source_session"]))
            if not isinstance(record, dict) or record.get("parse_error") or record.get("step_id") != operation["step_id"]:
                raise ValueError("Completed operation result_path has no matching accepted Spirit record")
            return record.get("output") or encode(record.get("strategy", record))
        if isinstance(operation.get("result_message"), str):
            return operation["result_message"]
    return None


def _input(plan, source, dialogue, entry, actor, run, answered):
    event = entry["id"]
    text = entry.get("user_text", entry.get("text", ""))
    if not isinstance(text, str) or not text.strip():
        raise ValueError(f"Dialogue input {event!r} has no original text")
    mid = ident(source, "spirit-input", event)
    source_key = entry.get("source_key", f"dialogue-context:{dialogue['id']}:{event}")
    plan["messages"].append({"id": mid, "actor": "human", "recipient": actor, "kind": "legacy_dialogue",
        "content": [{"type": "text", "text": text}], "step_id": None, "created_at": stamp(entry.get("created_at")),
        "source_key": source_key, "source_record": deepcopy(entry.get("source_input", entry))})
    input_id = None
    if run and not answered:
        reply_id = entry.get("reply_id")
        label = "Human reply" if reply_id else "Human message" if event == dialogue["id"] else "Human follow-up"
        origin = f"reply-to-request #{reply_id}" if reply_id else "ordinary-message"
        if event != dialogue["id"] and dialogue.get("reply_id"):
            origin += f"; dialogue=reply-to-request #{dialogue['reply_id']}"
        exact = f"{label} ({event}) [{origin}]:\n{text}"
        existing = [m for m in run["messages"] if m["role"] == "user" and m["content"] == [{"type": "text", "text": exact}]]
        if len(existing) == 1:
            input_id = existing[0]["message_id"]
        else:
            # A compacted window is not evidence of an answered obligation.
            input_id = ident(source, "spirit-input-native", event)
            run.setdefault("inputs", []).append({"message": message(input_id, "user", exact), "applied": False,
                                                 "ordinal": len(run.get("inputs", [])) + 1})
    plan["replies"].append({"message_id": mid, "run_id": run["spec"]["run_id"] if run else None,
        "input_id": input_id, "state": "answered" if answered else "awaiting" if run else "pending"})


def _dialogue_records(plan, material, source, dialogue, actor, run):
    if not dialogue:
        return
    # Background observations and Core consultations are not human authorship.
    human = dialogue.get("origin") not in {"background_task", "core_request", "control_continuation"}
    if human:
        all_answered = (bool(dialogue.get("source_outcome")) or
                        dialogue.get("status") == "completed" and not dialogue.get("reply_pending")
                        and isinstance(dialogue.get("spirit_text"), str) and bool(dialogue["spirit_text"]))
        entries = [dialogue, *dialogue.get("inputs", [])]
        for index, entry in enumerate(entries):
            answered = all_answered and index <= int(dialogue.get("answered_inputs", 0))
            _input(plan, source, dialogue, entry, actor, run, answered)
    if dialogue.get("source_operator_id") is not None:
        plan["claimed_operator_ids"].append(dialogue["source_operator_id"])
    if dialogue.get("source_request"):
        row = dialogue["source_request"]
        plan["claimed_decision_ids"].append(row["id"])
        plan["messages"].append({"id": ident(source, "spirit-question", row["id"]), "actor": actor,
            "recipient": None, "kind": "legacy_decision_request", "content": [{"type": "text", "text": row["agent_message"]}],
            "step_id": None, "created_at": stamp(row.get("created_at")), "source_key": f"listening:{row['id']}:question",
            "source_record": deepcopy(row)})
    published_response = False
    for row in material["records"].get("operator_messages", []):
        value = document(row.get("text"))
        if row.get("kind") != "dialogue_context" or not isinstance(value, dict) or value.get("dialogue_id") != dialogue["id"]:
            continue
        author = main_actor(value.get("actor"))
        if author is None or not isinstance(value.get("text"), str):
            raise ValueError(f"dialogue_context operator {row['id']} has no exact author/text")
        published_response |= author != "human" and value.get("role") == "assistant"
        event = value.get("event_id")
        mid = ident(source, "spirit-input", event) if author == "human" else ident(source, "spirit-delivery", row["id"])
        if not any(m["id"] == mid for m in plan["messages"]):
            plan["messages"].append({"id": mid, "actor": author, "recipient": None, "kind": "legacy_dialogue",
                "content": [{"type": "text", "text": value["text"]}], "step_id": None,
                "created_at": stamp(value.get("created_at", row.get("created_at"))),
                "source_key": f"dialogue-context:{dialogue['id']}:{event}", "source_record": deepcopy(row),
                "source_run_id": run["spec"]["run_id"] if run and author != "human" else None})
        plan["claimed_operator_ids"].append(row["id"])
        if row.get("status") in {"pending", "reserved"}:
            plan["deliveries"].append({"message_id": mid, "source_run_id": run["spec"]["run_id"] if run else None})
    if dialogue.get("status") == "completed" and dialogue.get("spirit_text") and not published_response:
        saved = _index(material).get(dialogue["work_key"], {})
        wid = saved.get("work_id") if isinstance(saved, dict) else None
        key = f"{wid}:result" if wid else f"dialogue:{dialogue['id']}:result"
        plan["messages"].append({"id": ident(source, "spirit-response", key), "actor": actor, "recipient": None,
            "kind": "legacy_dialogue", "content": [{"type": "text", "text": dialogue["spirit_text"]}],
            "step_id": None, "created_at": stamp(dialogue.get("completed_at")), "source_key": key,
            "source_record": deepcopy(dialogue), "source_run_id": run["spec"]["run_id"] if run else None})


def _dispatch_dialogues(plan, material, work):
    """Transfer recorded reply intent, not old daemon execution or control PIDs."""
    result = {}
    records = material["records"]
    for key, job in work.items():
        if not key.startswith(("message-dispatch:", "reply-dispatch:")) or not isinstance(job, dict):
            continue
        if job.get("status") == "done":
            continue
        if job.get("kind") in {"approved_loop", "conversation_control"}:
            plan["evidence"].append({"source_key": key, "state": "control_owner_mapping_required", "record": deepcopy(job)})
            continue
        if job.get("status") in {"suspended", "retry_required"}:
            plan["evidence"].append({"source_key": key, "state": job["status"], "record": deepcopy(job)})
            continue
        if job.get("status") != "pending":
            plan["blocked"].append({"source_key": key, "missing": ["recognized dispatch status"], "record": deepcopy(job)})
            continue
        if key.startswith("message-dispatch:"):
            old_id = job.get("message_id")
            row = next((r for r in records.get("operator_messages", []) if r["id"] == old_id), None)
            work_key = f"work:message:{old_id}"
            if row and row.get("status") == "injected" and not work.get(work_key):
                plan["evidence"].append({"source_key": key, "state": "already_injected", "record": deepcopy(job)})
                continue
            if not row or row.get("kind") != "spirit_instruction":
                plan["blocked"].append({"source_key": key, "missing": ["original human operator message"], "record": deepcopy(job)})
                continue
            view = {"id": "operator:" + str(old_id), "user_text": row["text"], "source_operator_id": old_id,
                    "source_key": f"operator_messages:{old_id}", "source_input": deepcopy(row)}
        else:
            old_id = job.get("request_id")
            row = next((r for r in records.get("active_listening_requests", []) if r["id"] == old_id), None)
            meta = document(row.get("request_json")) if row else None
            work_key = f"work:followup:{old_id}"
            if work.get(f"followup-finished:{old_id}"):
                continue
            if (not row or row.get("status") != "resolved" or not isinstance(meta, dict)
                    or meta.get("source") == "core_step" or meta.get("dialogue_id")
                    or not (meta.get("source") == "spirit_closure" or meta.get("blocking") is False)):
                plan["blocked"].append({"source_key": key, "missing": ["original resolved nonblocking Spirit reply ownership"], "record": deepcopy(job)})
                continue
            view = {"id": "reply:" + str(old_id), "user_text": row.get("human_response", ""), "reply_id": old_id,
                    "source_request": deepcopy(row), "source_input": deepcopy(row), "source_key": f"listening:{old_id}:reply"}
        outcome_key = f"message-result:{old_id}" if key.startswith("message-dispatch:") else f"followup-result:{old_id}"
        outcome = work.get(outcome_key)
        if isinstance(outcome, dict) and outcome:
            view["source_outcome"] = {"work_key": outcome_key, "payload": deepcopy(outcome)}
        view.update(work_key=work_key, status="working" if work.get(work_key) else "pending",
                    created_at=row.get("resolved_at", row.get("created_at")),
                    source_dispatch={"work_key": key, "payload": deepcopy(job)}, responder={"actor": "spirit"})
        result[work_key] = view
    return result


def _claim_events(plan, material):
    represented = set()
    for row in plan["messages"]:
        key = row["source_key"]
        if key.startswith("dialogue-context:"):
            _, dialogue, event = key.split(":", 2)
            if row["actor"] == "human":
                represented.add(f"dialogue:{dialogue}:human" if event == dialogue else f"dialogue:{dialogue}:input:{event}")
            else:
                raw = document(row["source_record"].get("text"))
                if isinstance(raw, dict) and raw.get("work_id"):
                    represented.add(raw["work_id"] + ":result")
        elif key.startswith("operator_messages:") and row["actor"] == "human":
            represented.add("human:" + key.split(":", 1)[1])
        elif key.startswith("listening:"):
            represented.add(":".join(key.split(":")[:2]))
        else:
            represented.add(key)
    plan["claimed_event_ids"] = [row["id"] for row in material["records"].get("spirit_events", [])
                                 if row.get("source_key") in represented]


def _dispatch_guidance(plan, material, work, source, dialogue, run, binding):
    outcome = dialogue.get("source_outcome")
    if not outcome:
        return
    key, value = outcome["work_key"], outcome["payload"]
    receipt = work.get("guidance-delivery:" + key, {})
    delivery_id = receipt.get("message_id")
    row = next((row for row in material["records"].get("operator_messages", []) if row["id"] == delivery_id), None)
    if delivery_id and row is None:
        raise ValueError(f"guidance-delivery:{key} names absent operator message {delivery_id}")
    text = row["text"] if row else value.get("message") or encode(value)
    mid = ident(source, "spirit-delivery", delivery_id if row else key)
    plan["messages"].append({"id": mid, "actor": "SessionSpirit", "recipient": None, "kind": "legacy_spirit_guidance",
        "content": [{"type": "text", "text": text}], "step_id": binding["step_id"],
        "created_at": stamp((row or dialogue).get("created_at")), "source_run_id": binding["run_id"],
        "source_key": f"operator_messages:{delivery_id}" if row else key, "source_record": deepcopy(row or outcome)})
    if row:
        plan["claimed_operator_ids"].append(row["id"])
    if (row and row.get("status") in {"pending", "reserved"}) or (not receipt and value.get("message")):
        plan["deliveries"].append({"message_id": mid, "source_run_id": binding["run_id"]})
    if run["status"] == "completed":
        binding["consumed"] = 1


def _one(material, root, source, base_spec, work, key, saved, dialogue, operation, max_turns):
    actor = main_actor((dialogue.get("responder") or {}).get("actor", "spirit")) if dialogue else "SessionSpirit"
    if actor not in {"SessionSpirit", "Agent1", "Agent2", "Agent3", "Agent4"}:
        raise ValueError("Dialogue responder is not an original Main actor")
    branch = _branch(source, saved, dialogue, material, work) if dialogue and not dialogue.get("merged") else None
    kind = "branch" if branch else "spirit" if actor == "SessionSpirit" else "dialogue"
    step = operation.get("step_id") if operation else int(key.rsplit(":", 1)[1]) if key.startswith("work:boundary:") else None
    if branch:
        step = saved["branch_source"].get("step_id") if saved["branch_source"].get("owner") == "core" else None
    if step is not None and not any(s["ordinal"] == step for s in material["steps"]):
        if step != 0:
            raise ValueError("Spirit operation references an absent Core Step")
        step = None
    run_id = ident(source, "spirit-run", key)
    domain = {"kind": "standalone" if kind == "dialogue" else "spirit", "id": run_id,
              "session_id": base_spec["domain"]["session_id"]}
    if step:
        domain.update(step_id=ident(source, "step", step), loop_id=step_loop(loops(material, source), step)["id"])
    spec = {**deepcopy(base_spec), "run_id": run_id, "domain": domain}
    spec["tools"] = main_tools(spec.get("tools", []), actor)
    spec["external_tools"] = [t["name"] for t in spec["tools"] if t["name"] in {"active", "session", "ttcs", "knowledge", "read_source", "extensions"}]
    phase = {}
    if branch and saved["branch_source"].get("owner") == "core":
        original_step = next(item for item in material["steps"] if item["ordinal"] == step)
        phase = {"phase": original_step["phase"], "step_index": original_step["ordinal"]}
    current, context = _current_context(material, spec, actor, **phase)
    accepted = _accepted_output(saved, dialogue, operation, root, material)
    source_record = _source(material, work, key, saved, dialogue, operation)
    evidence = []
    if saved.get("messages") is not None:
        translated = checkpoint(saved, work, material, source, key)
        source_record["runtime_observations"] = translated["runtime_observations"]
        native = translated["messages"][1:]
        # System prompts are owner policy, not research history. Preserve any
        # historical embedded system record verbatim as an attributed observation.
        for item in native:
            if item["role"] in {"system", "developer"}:
                item["role"] = "user"
                item["content"].insert(0, {"type": "text", "text": "Historical v08 system record, not current execution instructions:"})
        messages = current[:2] + native
        messages.extend(item for item in current if item["message_id"] == "context-step")
        evidence.extend(translated["evidence"])
    else:
        if accepted is None and (saved or not (dialogue and dialogue.get("status") == "pending"
                or operation and operation.get("status") == "pending" and not operation.get("attempt_count"))):
            raise ValueError("Started work has no native messages/system_prompt/turn_number checkpoint")
        translated = {"turn_count": 0, "tools": [], "turns": [], "decisions": []}
        messages = current
        if accepted is not None:
            evidence.append({"source_key": key, "state": "accepted_result_only",
                "missing": ["native messages", "physical Turn ordinals", "original Turn count"],
                "meaning": "Terminal result receipt; zero imported Turns does not assert zero historical model calls"})
        elif operation:
            messages.append(message(ident(source, key, "task"), "user", operation["task_text"]))
        elif dialogue and dialogue.get("origin") in {"background_task", "core_request", "control_continuation"}:
            messages.append(message(ident(source, key, "task"), "user", dialogue["user_text"]))
        elif dialogue.get("source_request"):
            messages.append(message(ident(source, key, "original-question"), "user",
                "Original Spirit question, answered by the retained human input:\n" + dialogue["source_request"]["agent_message"]))
    if accepted is not None and not any(item["role"] == "assistant" and not item.get("tool_calls")
            and item["content"] == [{"type": "text", "text": accepted}] for item in messages):
        messages.append(message(ident(source, key, "accepted-output"), "assistant", accepted))
        source_record["accepted_output_message"] = {"message_id": messages[-1]["message_id"],
            "basis": "original responded checkpoint or completed dialogue/operation", "imported_turn": None}
    if actor != "SessionSpirit":
        messages.append(message(ident(source, key, "scope"), "user",
            f"This Run continues an independent human dialogue as {actor}, not a Core Step. "
            "Answer directly in prose. Do not publish Meta-Trace, commit a Step, or declare a Loop End. "
            "Keep the retained native observations and the original Main's research ownership."))
    if kind == "branch" and actor == "SessionSpirit":
        messages.append(message(ident(source, key, "scope"), "user",
            "This is the retained SessionSpirit dialogue branch. Return the actual answer and observations to Main at merge; "
            "do not take over its research work or repeat completed actions."))
    from .workspace_layout import model_locations
    messages.append(message(ident(source, key, "continuation"), "user",
        "Continue this same retained research conversation, including unfinished human requests and actual tool results. "
        "Use only the currently attached native tools for new actions. "
        "These file_locations are ordinary paths from the migrated Run's current directory, shared by file tools, Shell and Python. "
        "Old tool names and host paths remain source evidence, not aliases or current write targets.\n"
        + encode(model_locations(spec["working_directory"]))))
    status = "completed" if accepted is not None else "cancelled" if saved.get("status") == "cancelled" else "paused"
    if any(t["status"] != "completed" for t in translated["tools"]):
        if status in TERMINAL:
            raise ValueError("Terminal Spirit receipt conflicts with an unresolved native tool")
    # A follow-up not covered by the accepted answer keeps the same work alive.
    if dialogue and status == "completed" and (dialogue.get("reply_pending") or
            len(dialogue.get("inputs", [])) > int(dialogue.get("answered_inputs", saved.get("dialogue_input_count", 0)))):
        status = "paused"
        source_record["accepted_prior_output"] = accepted
    limit = saved.get("max_turns", max_turns)
    if limit is not None and (type(limit) is not int or limit <= 0):
        raise ValueError("Spirit max_turns must be an explicit positive limit")
    spec.update(messages=deepcopy(messages), budget={**spec.get("budget", {}), "max_turns": limit})
    source_record["turn_limit"] = {"value": limit, "source": "saved" if "max_turns" in saved else "explicit" if limit else "unknown"}
    source_record["archive"] = f"workspace:///Sessions/{domain['session_id']}/session.db"
    rows = [r for r in material["records"].get("llm_calls", []) if saved.get("work_id") and r.get("work_id") == saved["work_id"]]
    run = {"command_id": ident(source, "import-spirit", key),
        "source": {"identity": source + "/spirit/" + key, "sha256": digest(source_record), "record": source_record},
        "spec": spec, "status": status, "session_pause": status not in TERMINAL, "turn_count": translated["turn_count"],
        "messages": messages, "turns": translated["turns"], "tools": translated["tools"], "attempts": attempts(source, rows),
        "created_at": stamp((dialogue or operation or {}).get("created_at"))}
    if status == "completed":
        run["result"] = {"content": [{"type": "text", "text": accepted}]}
    delivered = bool(operation and operation.get("status") == "completed" or
                     dialogue and dialogue.get("status") == "completed" and not dialogue.get("reply_pending"))
    context.update(messages=deepcopy(messages), content_sha256=context_digest(messages), legacy_spirit=source_record,
                   purpose="step_boundary" if operation and operation["phase"] == "step_boundary" else "dialogue")
    if step:
        context["after_step_id"] = domain["step_id"]
    binding = {"run_id": run_id, "work_key": key, "actor": actor, "kind": kind, "step_id": domain.get("step_id"),
        "parent_run_id": branch["source_run_id"] if branch else None, "consumed": int(status in TERMINAL and delivered),
        "checkpoint": context}
    if branch:
        binding["branch"] = branch
        binding["consumed"] = 0
    decisions = []
    for item in translated["decisions"]:
        row = item["source"]
        decisions.append({"id": ident(source, "decision", row["id"]), "actor": actor, "step_id": domain.get("step_id"),
            "run_id": run_id, "tool_call_id": item["tool_call_id"], "question": row["agent_message"], "options": [],
            "status": "pending", "source_record": row, "created_at": stamp(row.get("created_at"))})
    return run, binding, decisions, evidence, [r["id"] for r in rows]


def plan_spirit(material, root, source_key, base_spec, *, max_turns=None):
    """Return deterministic native plans and ordinary Core row projections.

    `root` is the frozen exported Session directory, `base_spec` carries the
    destination scope/session/workspace/model/tools/shared budget group. Receipts
    for the commit hook are the owner's `(RunImportRequest, snapshot, usage)`
    triples; lookup is by spec.run_id, never list position. No schema is added.
    """
    plan = {key: [] for key in ("runs", "bindings", "messages", "replies", "decisions", "deliveries", "evidence", "blocked",
                               "claimed_call_ids", "claimed_operator_ids", "claimed_decision_ids", "claimed_observation_refs")}
    work = _index(material)
    dialogues = {value["work_key"]: value for key, value in work.items()
                 if key.startswith("dialogue:") and isinstance(value, dict) and value.get("work_key")}
    for key, value in _dispatch_dialogues(plan, material, work).items():
        if key in dialogues:
            plan["blocked"].append({"source_key": key, "missing": ["single original dialogue/dispatch owner"], "record": value})
        else:
            dialogues[key] = value
    operations = {}
    for row in material["records"].get("spirit_operations", []):
        try:
            operations[_operation_key(row)] = row
        except ValueError as error:
            plan["blocked"].append({"source_key": f"spirit_operations:{row.get('phase')}:{row.get('step_id')}",
                                    "missing": [str(error)], "record": deepcopy(row)})
    candidates = sorted({key for key, value in work.items() if key.startswith("work:") and value} | dialogues.keys() | operations.keys())
    for key in candidates:
        saved, dialogue, operation = work.get(key, {}), dialogues.get(key, {}), operations.get(key, {})
        partial = {field: [] for field in plan}
        try:
            if not isinstance(saved, dict):
                raise ValueError("spirit_work.payload is not an object")
            if dialogue.get("merged"):
                actor = main_actor((dialogue.get("responder") or {}).get("actor", "spirit"))
                if actor is None:
                    raise ValueError("Merged dialogue has no recorded author")
                _dialogue_records(partial, material, source_key, dialogue, actor, None)
                partial["evidence"].append({"source_key": key, "state": "already_merged", "record": _source(material, work, key, saved, dialogue, operation)})
            else:
                run, binding, decisions, evidence, claimed = _one(material, root, source_key, base_spec, work, key, saved, dialogue, operation, max_turns)
                partial["runs"].append(run)
                partial["bindings"].append(binding)
                partial["decisions"].extend(decisions)
                partial["evidence"].extend(evidence)
                partial["claimed_call_ids"].extend(claimed)
                partial["claimed_observation_refs"].extend(row["_legacy_observation_ref"]
                    for row in run["source"]["record"].get("runtime_observations", []) if "_legacy_observation_ref" in row)
                partial["claimed_decision_ids"].extend(d["source_record"]["id"] for d in decisions)
                _dialogue_records(partial, material, source_key, dialogue, binding["actor"], run)
                _dispatch_guidance(partial, material, work, source_key, dialogue, run, binding)
                if operation:
                    _guidance(partial, material, source_key, operation, run, binding)
            for field in plan:
                plan[field].extend(partial[field])
        except (ValueError, KeyError, TypeError) as error:
            plan["blocked"].append({"source_key": key, "missing": [str(error)],
                                    "record": _source(material, work, key, saved if isinstance(saved, dict) else {}, dialogue, operation)})
    parents = {binding["parent_run_id"] for binding in plan["bindings"] if binding["kind"] == "branch"}
    for run in plan["runs"]:
        if run["spec"]["run_id"] in parents and run["status"] not in TERMINAL:
            run["session_pause"] = False
    plan["session_id"] = base_spec["domain"]["session_id"]
    plan["messages"].sort(key=lambda row: row["created_at"])
    _claim_events(plan, material)
    return plan


def _guidance(plan, material, source, operation, run, binding):
    delivery_id = operation.get("delivery_message_id")
    row = next((r for r in material["records"].get("operator_messages", []) if r["id"] == delivery_id), None)
    if delivery_id and row is None:
        raise ValueError(f"Spirit delivery_message_id {delivery_id} has no original operator record")
    text = row.get("text") if row else operation.get("result_message")
    if not text and run["status"] == "completed" and operation.get("allow_injection"):
        value = document(run["result"]["content"][0]["text"])
        if isinstance(value, dict) and value.get("completion") != "complete":
            text = value.get("message")
    if row:
        plan["claimed_operator_ids"].append(row["id"])
    if not text:
        return
    mid = ident(source, "spirit-delivery", delivery_id if row else binding["work_key"])
    plan["messages"].append({"id": mid, "actor": "SessionSpirit", "recipient": None, "kind": "legacy_spirit_guidance",
        "content": [{"type": "text", "text": text}], "step_id": binding["step_id"],
        "created_at": stamp((row or operation).get("created_at")), "source_run_id": binding["run_id"],
        "source_key": f"operator_messages:{delivery_id}" if row else binding["work_key"] + ":result",
        "source_record": deepcopy(row or operation)})
    if not row or row.get("status") in {"pending", "reserved"}:
        plan["deliveries"].append({"message_id": mid, "source_run_id": binding["run_id"]})
    # This accepted answer is published by the commit hook, never again by consume.
    if run["status"] == "completed":
        binding["consumed"] = 1
