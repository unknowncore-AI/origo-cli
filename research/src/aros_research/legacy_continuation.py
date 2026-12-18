"""Transfer stopped v08 research into the existing Core and Harness owners.

Unlike legacy.import_v08 this restores real domain Steps and cumulative usage.
An explicit source handoff is required; this module never stops the old owner.
Native imports commit first while paused. The domain becomes visible atomically
only after every receipt is durable; retries reuse the same frozen source.
"""
from copy import deepcopy
import json
from pathlib import Path

from .context.history_selection import history_step_is_complete
from .core.store import encode, identity, validate_session_id
from .core.allowance import usage_projection
from .legacy_continuation_source import freeze, digest
from .legacy_continuation_runs import core_run, core_calls, ident, attempts, stamp, message, document
from .legacy_continuation_loops import loops, step_loop
from .legacy_continuation_runtime import background_tasks


def continue_v08(service, source, *, scope, workspace_root, model, command_id,
                 source_identity, handoff, max_total_tokens, session_id=None,
                 runtime_source=None, max_turns=None):
    """Import an offline handoff; ordinary Session resume activates it later.

    max_total_tokens is an explicit cumulative limit, including old consumption.
    A missing old Turn limit remains unknown in provenance and imports as a
    nullable, unlimited max_turns unless an explicit limit is selected. Known
    original limits are preserved. Source control/limits stay in
    migration evidence; no old running flag authorizes concurrent dispatch.
    """
    if not command_id or not source_identity or not isinstance(handoff, dict) or handoff.get("state") != "retired" or not handoff.get("receipt"):
        raise ValueError("Continuation needs source_identity, command_id and an explicit retired-owner handoff receipt")
    if max_total_tokens is not None and (type(max_total_tokens) is not int or max_total_tokens <= 0):
        raise ValueError("Select an explicit positive or unlimited cumulative token limit")
    source, root = Path(source).absolute(), Path(workspace_root).resolve()
    if root == source or root.is_relative_to(source):
        raise ValueError("The new workspace cannot be inside the source export")
    sid = validate_session_id(session_id or source.name)
    key = ident(source_identity, scope, "continuation")
    request = dict(source=str(source), source_identity=source_identity, scope=scope, workspace_root=str(root),
        model=model, session_id=sid, handoff=handoff, max_total_tokens=max_total_tokens, max_turns=max_turns,
        runtime_source=str(Path(runtime_source).absolute()) if runtime_source is not None else None)
    with service.store.transaction(owner=("legacy_import", key), command_id=command_id):
        replay = service.store.replay(command_id, "continue_v08", request)
        previous = service.store.one("SELECT * FROM research_legacy_imports WHERE command_id=:key", {"key": key})
        if previous and previous["request"] != encode(request):
            raise ValueError("This source identity already has another destination or continuation configuration")
        if previous is None:
            if service.store.one("SELECT id FROM research_sessions WHERE id=:id", {"id": sid}):
                raise ValueError("Continuation cannot overwrite an existing Session")
            service.db.execute("""INSERT INTO research_legacy_imports(command_id,request,session_id,state,frozen)
                VALUES(:key,:request,:session,'pending',:frozen)""",
                {"key": key, "request": encode(request), "session": sid,
                 "frozen": encode({"capture_command": identity("legacy-capture")})})
    if replay or previous and previous["state"] == "completed":
        return _view(service, sid)
    target = root / "Sessions" / sid
    def prepare(material, archive, sha):
        from .core.tool_catalog import main_tools
        catalog = main_tools(service.tool_catalog() if service.tool_catalog else [])
        return _prepare(material, archive, target, request, key, sha, catalog)
    frozen = freeze(service, source, request, key, prepare=prepare)
    prepared = frozen["prepared"]
    material, runs, group = prepared["material"], prepared["runs"], prepared["group"]
    service.gateway.restore_workspace(frozen["source_snapshot"]["snapshot_id"],
                                      target.relative_to(root).as_posix(), key + ":workspace")
    projection = {name: frozen[name] for name in ("request", "material", "files", "source_sha256")}
    service.gateway.write_text((target.relative_to(root) / ".aros-continuation.json").as_posix(), encode(projection))
    service.gateway.control_domain(scope, sid, "pause", key + ":pause", expected_revision=0)
    budget = service.gateway.update_budget_group(group, scope, max_total_tokens, key + ":budget", expected_revision=0)
    receipts = []
    for run in runs:
        receipts.append((run, service.gateway.import_run(run), service.gateway.usage(run["spec"]["run_id"])))
    instruction_locks = [("command", ident(prepared["source_key"], "instruction", target)) for target in material["instructions"]]
    with service.store.transaction(sid, owner=("legacy_import", key), command_id=command_id, owners=instruction_locks):
        previous = service.store.one("SELECT state FROM research_legacy_imports WHERE command_id=:key", {"key": key})
        if previous["state"] != "completed":
            _commit(service, material, frozen, request, receipts, group, budget, prepared["loop_records"],
                    prepared["steps_limit"], prepared["cwd"], prepared["catalog"], prepared["spirit"])
            service.db.execute("UPDATE research_legacy_imports SET state='completed' WHERE command_id=:key", {"key":key})
        service.store.remember(command_id, "continue_v08", request, {"id":sid})
    return _view(service, sid)


def _prepare(material, archive, target, request, key, source_sha256, catalog):
    """Read-only construction against the staged copy; no native commands."""
    material = deepcopy(material)
    sid, scope = request["session_id"], request["scope"]
    root, model, source_identity = Path(request["workspace_root"]), request["model"], request["source_identity"]
    max_total_tokens, max_turns, handoff = request["max_total_tokens"], request["max_turns"], request["handoff"]
    metadata = material["legacy_metadata"]
    from .legacy import compatible_mode
    material["mode_mapping"] = {"version":1,"source":metadata.get("research_mode"),"target":compatible_mode(material["mode"])}
    material["mode"] = material["mode_mapping"]["target"]
    if not material["original_goal"]:
        raise ValueError("The original goal and mode are required for same-task continuation")
    try:
        steps_limit = int(metadata["max_steps"])
    except (KeyError, ValueError, TypeError) as error:
        raise ValueError("The original cumulative max_steps is missing; it cannot be inferred from completed Steps") from error
    if steps_limit <= 0:
        raise ValueError("The original cumulative Step limit is invalid")
    if "max_total_tokens" in metadata and document(metadata["max_total_tokens"]) != max_total_tokens:
        raise ValueError("The selected allowance differs from the retained original token limit")
    steps = material["steps"]
    if [s["ordinal"] for s in steps] != list(range(1, len(steps) + 1)):
        raise ValueError("A contiguous original Step ledger is required; missing Steps cannot be fabricated")
    unfinished = [s for s in steps if not history_step_is_complete(s)]
    if len(unfinished) > 1 or unfinished and unfinished[0] is not steps[-1]:
        raise ValueError("Multiple or earlier incomplete Steps need explicit source-owner reconciliation")
    if not material["runtime"]["provided"]:
        raise ValueError("Missing exported Runtime ledger; absence is not an empty ledger: "
            + encode(material["runtime"]["source_coverage"]))
    cwd = (target.relative_to(root) / "workspace").as_posix() if (archive / "workspace").is_dir() else target.relative_to(root).as_posix()
    group = ident(source_identity, scope, "budget")
    source_key = source_identity + "/" + digest(scope)
    loop_records = loops(material, source_key)
    base_spec = {"scope":scope, "model":model, "workspace_root":str(root), "working_directory":cwd,
        "budget_group_id":group, "tools":catalog, "domain":{"kind":"standalone","id":sid,"session_id":sid}}
    from .legacy_continuation_spirit import plan_spirit
    spirit = plan_spirit(material, archive, source_key, base_spec, max_turns=max_turns)
    if spirit["blocked"]:
        raise ValueError("Spirit continuation is missing exact source evidence: " + encode(spirit["blocked"]))
    claimed_calls = set(spirit["claimed_call_ids"])
    if len(claimed_calls) != len(spirit["claimed_call_ids"]):
        raise ValueError("One original physical call was claimed by multiple Spirit owners")
    claimed_observations = set(spirit["claimed_observation_refs"])
    core_material = {**material, "records": {**material["records"],
        "llm_calls":[r for r in material["records"]["llm_calls"] if r["id"] not in claimed_calls]},
        "runtime":{**material["runtime"], "tool_calls":[r for r in material["runtime"]["tool_calls"]
            if r["_legacy_observation_ref"] not in claimed_observations]}}
    runs = []
    for step in steps:
        step_id, run_id = ident(source_key, "step", step["ordinal"]), ident(source_key, "run", step["ordinal"])
        spec = {"run_id": run_id, "scope": scope,
                "domain": {"kind": "research_step", "id": step_id, "session_id": sid, "step_id": step_id,
                           "loop_id": step_loop(loop_records, step["ordinal"])["id"]},
                "model": model, "workspace_root": str(root), "working_directory": cwd, "budget_group_id": group,
                "tools": catalog, "external_tools": [t["name"] for t in catalog if t["name"] in {"active", "session", "ttcs", "knowledge", "read_source", "extensions"}]}
        run = core_run(core_material, step, archive, source_key, spec, max_turns)
        run["source"]["record"]["source_sha256"] = source_sha256
        run["source"]["record"]["handoff"] = handoff
        if history_step_is_complete(step):
            run["status"] = "completed"
            run["result"] = {"content": [{"type": "text", "text": encode(step["meta_trace"])}]}
        else:
            run["session_pause"] = True
        run["command_id"] = key + ":run:" + str(step["ordinal"])
        runs.append(run)
    material["runtime_continuation"] = background_tasks(material, list(zip(steps, runs)))
    # Runtime-only operations absent from the saved conversation cannot be
    # treated as safe to retry. They need an explicit effect receipt mapping.
    represented = {(s["ordinal"], t["call"]["provider_call_id"]) for s, r in zip(steps, runs) for t in r["tools"]}
    unmatched = [r for r in core_material["runtime"]["tool_calls"]
                 if (r.get("step_id"), r.get("call_id")) not in represented
                 and r.get("state") != "finished"]
    if unmatched:
        raise ValueError("Unresolved Runtime observations have no mapped tool boundary: "
            + encode(unmatched) + f"; full source: Sessions/{sid}/.aros-continuation.json; no Run activated")
    runs.extend(spirit["runs"])
    by_id = {r["spec"]["run_id"]:r for r in runs}
    for binding in spirit["bindings"]:
        if branch := binding.get("branch"):
            parent = by_id.get(branch["source_run_id"])
            if parent is None:
                raise ValueError("Original branch has no imported source Main")
            parent["session_pause"] = False
    for run in spirit["runs"]:
        run["source"]["record"].update(source_sha256=source_sha256, handoff=handoff)
    core_ids = {r["id"] for step in steps for r in core_calls(core_material, step)}
    remaining_calls = [r for r in material["records"]["llm_calls"] if r["id"] not in core_ids | claimed_calls]
    if remaining_calls:
        # v08 had calls outside a Core Step, not an invented historical Turn.
        # This stopped native container binds their actual ledger to the allowance.
        run_id = ident(source_key, "unassigned-usage")
        runs.append({"command_id": key + ":unassigned-usage", "source": {"identity": source_key + "/unassigned-usage",
            "sha256": digest(remaining_calls), "record": {"historical_run_identity": None, "kind": "source_usage_container"}},
            "spec": {"run_id": run_id,"scope": scope,"domain": {"kind": "standalone", "id":run_id,"session_id":sid},
                "model":model,"workspace_root":str(root),"working_directory":cwd,"budget_group_id":group,"messages":[]},
            "status":"cancelled","turn_count":0,"messages":[],"created_at":stamp(None),"attempts":attempts(source_key,remaining_calls)})
    operators = {r["source_record"]["id"]:r for r in material["conversation"] if r["kind"] == "legacy_operator_messages"}
    for row in material["records"]["operator_messages"]:
        if (row["id"] not in spirit["claimed_operator_ids"] and row.get("status") in {"pending","reserved"}
                and str(row.get("text", "")).strip() and row["id"] not in operators):
            raise ValueError(f"Pending operator message {row['id']} has no supported original author/content mapping")
    return {"material":material, "runs":runs, "group":group, "loop_records":loop_records,
            "steps_limit":steps_limit, "cwd":cwd, "catalog":catalog, "source_key":source_key, "spirit":spirit}


def _commit(service, material, frozen, request, receipts, group, budget, loop_records, limit, cwd, catalog, spirit):
    from .workspace_layout import session_directory
    sid, scope = request["session_id"], request["scope"]
    revision = len(material["goal_versions"])
    created = stamp(material["steps"][0]["source_record"].get("started_at")) if material["steps"] else stamp(None)
    loop = loop_records[-1]["id"]
    service.db.execute("""INSERT INTO research_sessions
        (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,instructions,max_steps,max_total_tokens,current_loop,paused,cancelled,created_at,working_directory,session_directory)
        VALUES(:id,:goal,:revision,:scope,:root,:model,:tools,:mode,'',:limit,:tokens,:loop,1,0,:created,:cwd,:session_directory)""",
        {"id":sid,"goal":material["original_goal"],"revision":revision,"scope":encode(scope),"root":request["workspace_root"],
         "model":encode(request["model"]),"tools":encode(catalog),"mode":material["mode"],"limit":limit,
         "tokens":request["max_total_tokens"],"loop":loop,"created":created,"cwd":cwd,
         "session_directory":session_directory(sid, cwd)})
    for number, goal in enumerate(material["goal_versions"], 1):
        service.db.execute("""INSERT INTO research_goals(session_id,revision,goal,reason,created_at)
            VALUES(:session,:revision,:goal,'Retained v08 human goal',:created)""", {"session":sid,"revision":number,"goal":goal,"created":created})
    source_key = request["source_identity"] + "/" + digest(scope)
    latest = material["steps"][-1] if material["steps"] else None
    relay = (latest.get("meta_trace") or {}).get("Cell-Relay", {}) if latest else {}
    status = "completed" if material["legacy_metadata"].get("engine_status") in {"completed", "completed_verified"} else "active"
    role = latest["role"] if latest and not history_step_is_complete(latest) else "Agent4" if relay.get("state") == "End" else relay.get("rx_agent", "Agent1")
    phase = latest["phase"] if latest and not history_step_is_complete(latest) else relay.get("rx_stage", "Explore")
    for record in loop_records:
        current = record["id"] == loop
        service.db.execute("""INSERT INTO research_loops(id,session_id,ordinal,goal_revision,mode,max_steps,status,next_role,next_phase,created_at)
            VALUES(:id,:session,:ordinal,:revision,:mode,:limit,:status,:role,:phase,:created)""",
            {"id":record["id"],"session":sid,"ordinal":record["ordinal"],"revision":record["goal_revision"],
             "mode":material["mode"],"limit":limit,"status":status if current else "completed",
             "role":role if current else record["next_role"],"phase":phase if current else record["next_phase"],"created":record["created_at"]})
    service.db.execute("""INSERT INTO research_budget_groups(session_id,group_id,revision,synced_revision,remote_revision,owner_scope)
        VALUES(:session,:group,2,1,:revision,:scope)""",
        {"session":sid,"group":group,"revision":budget["revision"],"scope":encode(budget["scope"])})
    from .run_projection import step_projection
    for step in material["steps"]:
        complete = history_step_is_complete(step)
        owner = step_loop(loop_records, step["ordinal"])
        checkpoint = {"goal_revision":owner["goal_revision"],"mode":material["mode"],"legacy_source":step,
                      "legacy_source_identity":request["source_identity"],"historical_file_snapshots":False}
        service.db.execute("""INSERT INTO research_steps(id,session_id,loop_id,ordinal,role,phase,status,run_id,meta_trace,checkpoint,trace_record,created_at,committed_at)
            VALUES(:id,:session,:loop,:ordinal,:role,:phase,:status,:run,:trace,:checkpoint,:trace_record,:created,:committed)""",
            {"id":ident(source_key,"step",step["ordinal"]),"session":sid,"loop":owner["id"],"ordinal":step["ordinal"],"role":step["role"],"phase":step["phase"],
             "status":"committed" if complete else "prepared","run":ident(source_key,"run",step["ordinal"]),
             "trace":encode(step["meta_trace"]) if step["meta_trace"] else None,"checkpoint":encode(checkpoint),
             "trace_record":encode(step_projection(step["meta_trace"], None)) if complete else None,
             "created":stamp(step["source_record"].get("started_at")),"committed":stamp(step["source_record"].get("finished_at")) if complete else None})
    for plan, snapshot, usage in receipts:
        step_id = plan["spec"]["domain"].get("step_id")
        step = next((s for s in material["steps"] if ident(source_key,"step",s["ordinal"]) == step_id), None)
        from .run_projection import spec_projection, snapshot_projection, spec_control_projection, snapshot_control_projection
        service.db.execute("""INSERT INTO research_runs
            (id,session_id,step_id,actor,kind,spec,snapshot,trace_spec,trace_snapshot,control_data,revision,status,consumed,usage,created_at)
            VALUES(:id,:session,:step,:actor,:kind,:spec,:snapshot,:trace_spec,:trace_snapshot,:control,:revision,:status,:consumed,:usage,:created)""",
            {"id":plan["spec"]["run_id"],"session":sid,"step":step_id,"actor":step["role"] if step else "auxiliary",
             "kind":"core" if step else "auxiliary","spec":encode(plan["spec"]),"snapshot":encode(snapshot),
             "trace_spec":encode(spec_projection(plan["spec"], step["role"] if step else "auxiliary")),
             "trace_snapshot":encode(snapshot_projection(snapshot)),
             "control":encode({"spec":spec_control_projection(plan["spec"]), "snapshot":snapshot_control_projection(snapshot)}),
             "revision":snapshot["revision"],"status":snapshot["status"],"consumed":int(snapshot["status"] in {"completed","cancelled","failed"}),
             "usage":encode(usage_projection(usage)),"created":plan["created_at"]})
        service.db.execute("INSERT INTO research_budget_members(run_id,group_id,migrated) VALUES(:run,:group,1)", {"run":plan["spec"]["run_id"],"group":group})
    from .legacy_continuation_spirit_commit import commit_spirit
    commit_spirit(service, spirit, receipts)
    origin = {"format":"qiushi-v08", "session_id":material["source_session"], "mode_mapping":material.get("mode_mapping"),
              "archive":f"workspace:///Sessions/{sid}/session.db", "historical_file_snapshots":False}
    inherited = {**deepcopy(material), "steps":[], "origin":origin,
        "migration":{"source_identity":request["source_identity"],"source_sha256":frozen["source_sha256"],
            "handoff":request["handoff"],"source_status":material["legacy_metadata"].get("engine_status"),
            "native_activation":"paused", "token_limit_source":"saved" if "max_total_tokens" in material["legacy_metadata"] else "explicit_migration_configuration",
            "original_token_limit":"unknown" if "max_total_tokens" not in material["legacy_metadata"] else document(material["legacy_metadata"]["max_total_tokens"]),
            "loop_history":loop_records, "in_loop_goal_history":"only explicitly retained goals; intermediate revisions unknown"}}
    inherited["migration"]["runtime"] = {"source_coverage":material["runtime"]["source_coverage"],
        "tasks":material["runtime_continuation"], "reconciliation":"/v1/runs/{run_id}/tool-reconciliations"}
    inherited["migration"]["spirit"] = {"evidence":spirit["evidence"],
        "claimed_call_ids":spirit["claimed_call_ids"], "claimed_observation_refs":spirit["claimed_observation_refs"]}
    projected_operators = set(spirit["claimed_operator_ids"]) | {
        r["id"] for r in material["records"]["operator_messages"] if r.get("status") in {"pending","reserved"} and str(r.get("text", "")).strip()}
    # Projection de-duplication uses source table and row identity. The original
    # records and frozen archive remain complete, including identical texts.
    inherited["conversation"] = [r for r in inherited["conversation"]
        if not (r["kind"] == "legacy_operator_messages" and r["source_record"]["id"] in projected_operators)
        and not (r["kind"] == "legacy_active_listening_requests" and r["source_record"]["id"] in spirit["claimed_decision_ids"])
        and not (r["kind"] == "legacy_spirit_events" and r["source_record"]["id"] in spirit.get("claimed_event_ids", []))]
    service.db.execute("INSERT INTO research_inherited_context(session_id,payload,native) VALUES(:session,:payload,:native)",
        {"session":sid,"payload":encode(inherited),"native":encode({"archive":origin["archive"]})})
    service.db.execute("INSERT INTO research_default_tools(session_id) VALUES(:session)", {"session":sid})
    # Unbound legacy questions are actual pending decisions, not a synthesized
    # tool result. resolve_decision delivers their answers through _deliver_message.
    for row in material["legacy_pending_decisions"]:
        if row["id"] in spirit["claimed_decision_ids"]:
            continue
        old_step = next((s for s in material["steps"] if s["ordinal"] == row.get("step_id")), None)
        actor = old_step["role"] if old_step else "SessionSpirit"
        step_id = ident(source_key,"step",old_step["ordinal"]) if old_step else None
        run_id = ident(source_key,"run",old_step["ordinal"]) if old_step and not history_step_is_complete(old_step) else None
        service.db.execute("""INSERT INTO research_decisions(id,session_id,actor,step_id,run_id,question,options,goal_revision,status,created_at)
            VALUES(:id,:session,:actor,:step,:run,:question,'[]',:revision,'pending',:created)""",
            {"id":ident(source_key,"decision",row["id"]),"session":sid,"actor":actor,"step":step_id,"run":run_id,
             "question":row["agent_message"],"revision":revision,"created":stamp(row.get("created_at"))})
    operators = {row["source_record"]["id"]:row for row in material["conversation"] if row["kind"] == "legacy_operator_messages"}
    for row in material["records"]["operator_messages"]:
        if row["id"] in spirit["claimed_operator_ids"]:
            continue
        if row.get("status") not in {"pending", "reserved"} or not str(row.get("text", "")).strip():
            continue
        original = operators.get(row["id"])
        if original is None:
            raise ValueError(f"Pending operator message {row['id']} has no supported original author/content mapping")
        mid = service.store.message(sid,original["actor"],original["content"],kind="legacy_pending_input")
        service._deliver_message(mid)
    for task in material["runtime_continuation"]:
        if task["delivery"] in {"retained_for_next_main", "execution_owner_mapping_required"}:
            service.store.message(sid,"runtime",[{"type":"text", "text":
                "Original background task observation; no new execution or result is inferred.\n" + encode(task)}],
                kind="legacy_runtime_observation")
    for target, instruction in material["instructions"].items():
        from .core.instructions import revise
        revise(service,sid,target=target,content=instruction["content"],reason="Retained original instruction",
               expected_revision=0, source={"kind":"v08_import","path":instruction["path"]},command_id=ident(source_key,"instruction",target))
    service.store.event(sid,"legacy_continuation_imported",inherited["migration"])


def _view(service, session_id):
    result = service.snapshot(session_id)
    saved = service.store.one("SELECT payload FROM research_inherited_context WHERE session_id=:id", {"id":session_id})
    inherited = document(saved["payload"]) if saved else {}
    result["migration"] = inherited.get("migration")
    return result
