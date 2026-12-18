"""Capacity-packed collection inputs with bounded planning state and early dispatch."""
import json

from ._storage import encoded
from .collection_overview import base_manifest, member_acquisition, member_plan, _retain
from . import collection_tail, collection_tree


def plan(overview, request, original):
    manifest = base_manifest(overview, request, original)
    old = manifest["collection"]
    manifest["collection"] = {"format": 3, "phase": "reading", "frontier": [collection_tree.root(manifest["source"])],
        "limits": old["limits"], "ocr": old["ocr"], "files": [], "sections": [], "pending_stages": [],
        "entry_count": 0, "discovered_files": 0, "planned_files": 0, "readable_files": 0,
        "next_stage": 0, "represented_chars": 0, "represented_sections": 0}
    return manifest


def _scan(overview, request, manifest):
    state = manifest["collection"]
    if state["format"] == 3:
        return collection_tree.scan(overview, request, manifest)
    directory = state["directories"][0]
    page = overview.knowledge.collection_entries(request["material_ref"], scope=manifest["source"]["scope"],
        path=directory["path"], cursor=directory["cursor"], limit=50)
    _retain(overview, request, [page, *({"ref": item["ref"], "scope": page["scope"]}
                                      for item in page["items"] if item["kind"] == "file" and item.get("ref"))])
    directory["cursor"] = page["next_cursor"]
    if page["next_cursor"] is None:
        state["directories"].pop(0)
    state["directories"].extend({"path": item["path"], "cursor": None}
                                for item in page["items"] if item["kind"] == "directory")
    files = [item for item in page["items"] if item["kind"] == "file"]
    state["files"].extend(files)
    state["discovered_files"] += len(files)
    state["entry_count"] += len(page["items"])
    if not state["directories"]:
        manifest["parsing"]["inventory_complete"] = True
        manifest["parsing"]["total_files"] = state["discovered_files"]


def _prepare_member(overview, request, generation, manifest):
    state = manifest["collection"]
    entry = state["files"][0]
    acquisition = member_acquisition(overview, request, generation, manifest, entry) if entry.get("ref") else None
    if acquisition and acquisition[1]["status"] in {"pending", "paused"}:
        return acquisition[1]
    planned = member_plan(overview, request, generation, manifest, entry, state["planned_files"], acquisition=acquisition)
    sections, member, chars, retained = planned
    entry = state["files"].pop(0)
    state["planned_files"] += 1
    if member.get("collection") and state["format"] == 3:
        collection_tree.expand(overview, request, manifest, entry, member)
        state["sections"].extend(sections)
        return None
    if retained is None:
        state["active_member"] = collection_tail.start(member, state)
    sections[0]["_member"] = member
    if retained is not None:
        sections[0]["_retained"] = retained
    state["sections"].extend(sections)
    readable = member["representation_ref"] is not None and not member.get("unread")
    state["readable_files"] += readable
    manifest["parsing"]["parsed_files"] += member["representation_ref"] is not None
    manifest["parsing"]["partial_files"] += member["representation_ref"] is not None and member["parsing"].get("status") != "ready"
    manifest["parsing"]["unread_files"] = max(0, manifest["parsing"]["total_files"] - state["readable_files"])
    manifest["total_chars"] += chars
    return None


def _continue_member(overview, request, generation, manifest):
    state = manifest["collection"]
    member = state["active_member"]["member"]
    def counts():
        parsed = member["representation_ref"] is not None
        return parsed, parsed and not member.get("unread"), parsed and member["parsing"].get("status") != "ready"
    before = counts()
    continued = collection_tail.advance(overview, request, generation, manifest)
    if continued is None:
        return False
    sections, chars = continued
    after = counts()
    manifest["parsing"]["parsed_files"] += after[0] - before[0]
    state["readable_files"] += after[1] - before[1]
    manifest["parsing"]["partial_files"] += after[2] - before[2]
    manifest["parsing"]["unread_files"] = max(0, manifest["parsing"]["total_files"] - state["readable_files"])
    state["sections"].extend(sections)
    manifest["total_chars"] += chars
    return True


def _retained_output(inputs):
    return {"overview": "\n\n".join(item["path"] + ":\n" + item["_retained"]["overview"] for item in inputs),
            "request_view": "", "covered_inputs": [item["id"] for item in inputs], "reused": True,
            "source_run_ids": list(dict.fromkeys(run for item in inputs for run in item["_retained"].get("source_run_ids", [])))}


def _pack(overview, request, generation, manifest):
    state = manifest["collection"]
    groups, loaded, work = {False: [], True: []}, [], 0
    continued = False
    while work < 50:
        if not state["sections"]:
            if state.get("active_member"):
                if continued or any(groups.values()):
                    break
                if not _continue_member(overview, request, generation, manifest):
                    break
                continued = True
                work += 1
            if not state["sections"]:
                if not state["files"] and state.get("frontier", state.get("directories")):
                    _scan(overview, request, manifest)
                    work += 1
                    continue
                if state["files"]:
                    waiting = _prepare_member(overview, request, generation, manifest)
                    if waiting is not None:
                        if waiting["status"] == "pending" and all(item.get("status") == "pending" for item in waiting["items"]):
                            state["sections"][:0] = [section for inputs in groups.values() for section in inputs]
                            return []
                        break
                    work += 1
                else:
                    state["phase"] = "ready"
                    parsing = manifest["parsing"]
                    if state["format"] == 3:
                        parsing["inventory_complete"] = True
                        parsing["total_files"] = state["discovered_files"]
                        parsing["unread_files"] = max(0, parsing["total_files"] - state["readable_files"])
                    parsing["status"] = "partial" if parsing["unread_files"] or parsing["partial_files"] else "ready"
                    break
        section = state["sections"][0]
        retained = "_retained" in section
        candidate = [*groups[retained], section]
        if retained:
            trial = [{"id": "retained", **_retained_output(candidate)}]
            fits = overview._fits(request, manifest, trial, "merge")
        else:
            content = overview._stage_inputs(request, {"kind": "extract", "inputs_json": encoded([section])})[0]
            fits = overview._fits(request, manifest, [*loaded, content])
        if not fits:
            if not groups[retained]:
                raise ValueError("Selected model capacity cannot hold a collection source range")
            break
        groups[retained].append(state["sections"].pop(0))
        if not retained:
            loaded.append(content)
        work += 1
    if state["phase"] == "ready" and not any(groups.values()) and not manifest["total_sections"]:
        groups[False].append({"id": "collection:structure", "start": 0, "end": 0, "byte_start": 0, "byte_end": 0,
            "structure": {"entry_count": state["entry_count"], "file_count": 0,
                          "read": {"action": "entries", "ref": request["material_ref"], "scope": manifest["source"]["scope"]}}})
    stages = []
    for retained, inputs in groups.items():
        if not inputs:
            continue
        stage = overview._stage(generation, "extract", 0, state["next_stage"], inputs)
        state["next_stage"] += 1
        if retained:
            stage["retained_output"] = _retained_output(inputs)
        stages.append(stage)
    state["pending_stages"].extend(stage["stage_id"] for stage in stages)
    manifest["total_sections"] += len(stages)
    return stages


def _progress(manifest):
    state = manifest["collection"]
    result = {"status": "partial", "sections_complete": state["phase"] == "ready" and not state["pending_stages"], "overview_complete": False,
            "basis": "collection_members", "total_chars": manifest["total_chars"],
            "represented_chars": state["represented_chars"], "total_sections": manifest["total_sections"],
            "represented_sections": state["represented_sections"], "source_parsing": manifest["parsing"]}
    if state.get("active_member"):
        active = state["active_member"]
        member = active["member"]
        result["member_continuation"] = {name: member[name] for name in ("path", "material_ref", "scope")}
        result["member_continuation"]["parsing"] = member["parsing"]
    return result


def resume_sources(overview, key, request, scope, generation, manifest, check):
    """Advance the existing two-batch window; Harness owns actual admission."""
    from .control_state import reading_state

    state = manifest["collection"]
    if not state["pending_stages"] and state["phase"] == "ready":
        return False
    active, errors = [], []

    def stage_row(stage_id):
        return dict(overview.db.execute("""SELECT * FROM knowledge_overview_stages
            WHERE task_key=:key AND stage_id=:stage""", {"key": key, "stage": stage_id}).fetchone())

    def advance(stage):
        if stage["output_json"] is None and stage["error_json"] is None:
            overview._advance(key, request, manifest, stage, check)
            stage = stage_row(stage["stage_id"])
        if stage["output_json"] is not None:
            state["pending_stages"].remove(stage["stage_id"])
            state["represented_chars"] += sum(item["end"] - item["start"] for item in json.loads(stage["inputs_json"]))
            state["represented_sections"] += 1
        elif stage["error_json"] is not None:
            errors.append(json.loads(stage["error_json"]))
        else:
            current = overview.db.execute("SELECT status,result_json FROM knowledge_overviews WHERE key=:key",
                                          {"key": key}).fetchone()
            active.append((current["status"], json.loads(current["result_json"] or "{}")))

    def can_start():
        return (not errors and len(active) < 2 and all(status == "running" for status, _ in active)
                and reading_state(overview.knowledge, "overview", key) == "active")

    # Observe all admitted stages before admitting another. A later completion
    # is retained independently, but cannot erase another stage's hold/error.
    unstarted = []
    for stage_id in list(state["pending_stages"]):
        stage = stage_row(stage_id)
        if stage["run_task_id"] is not None or stage["output_json"] is not None or stage["error_json"] is not None:
            advance(stage)
        else:
            unstarted.append(stage)
    for stage in unstarted:
        if not can_start():
            break
        advance(stage)

    if can_start() and not unstarted and state["phase"] != "ready":
        added = _pack(overview, request, generation, manifest)
        check()
        with overview.db.transaction(write=True, owner=("knowledge-overview", key)):
            overview.db.execute("UPDATE knowledge_overviews SET manifest_json=:manifest WHERE key=:key",
                                {"key": key, "manifest": encoded(manifest)})
            overview._save_stages(key, added)
        for planned in added:
            stage = stage_row(planned["stage_id"])
            if stage["output_json"] is not None or can_start():
                advance(stage)

    check()
    with overview.db.transaction(write=True, owner=("knowledge-overview", key)):
        overview.db.execute("UPDATE knowledge_overviews SET manifest_json=:manifest WHERE key=:key",
                            {"key": key, "manifest": encoded(manifest)})
    if active:
        # Keep collecting already admitted siblings after a failure. The final
        # error becomes terminal only when those accepted Runs have settled.
        status, result = min(active, key=lambda item: ("paused", "running", "waiting").index(item[0]))
    elif errors:
        status, result = ("cancelled" if any(error["run_status"] == "cancelled" for error in errors) else "partial"), {}
    else:
        status, result = "pending", {}
    if errors:
        result = {**result, "errors": errors}
    overview._update(key, status=status, result={**result, "coverage": _progress(manifest)})
    return True
