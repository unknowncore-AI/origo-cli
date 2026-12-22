from . import trace_views
from .views import read_snapshot
from .support_parent import memory_run


SECTIONS = ("main", "initial", "discussion", "support", "memory", "knowledge", "scaling")
TERMINAL = {"completed", "failed", "cancelled"}


def locations(rows):
    by_id = {row["id"]: row for row in rows}
    saved = {}
    result = {}
    for row in rows:
        current, initial = row, True
        path, visited, location = [], set(), {}
        while current and current["id"] not in visited:
            key = current["id"], initial
            if key in saved:
                location = saved[key]
                break
            path.append(key)
            visited.add(current["id"])
            step = current.get("step_id") or current.get("after_step_id")
            if step:
                location = {"step": step}
                break
            if current["kind"] == "spirit" and current.get("purpose") == "dialogue":
                initial = False
            if initial and current.get("purpose") == "initial_dialogue":
                location = {"initial": True}
                break
            current = by_id.get(current.get("parent_run_id"))
        for key in path:
            saved[key] = location
        result[row["id"]] = location
    return result


def support_section(row):
    if row.get("owner_ref") or memory_run(row):
        return "memory"
    if row["kind"] == "auxiliary":
        return {"Knowledge": "knowledge", "TTCS": "scaling"}.get(row["actor"].split("/")[0])
    return None


def sections(row, location):
    result = []
    support = support_section(row)
    if support:
        result.append(support)
    if location.get("initial"):
        result.append("initial")
    elif not location.get("step"):
        result.append("support" if row["kind"] == "auxiliary" else "discussion")
    if row["kind"] != "auxiliary" and not support and location:
        result.append("main")
    return result


def counts(rows):
    result = {"total": len(rows), "statuses": {}}
    for row in rows:
        status = row["status"]
        result["statuses"][status] = result["statuses"].get(status, 0) + 1
    return result


def summary(rows, steps):
    places = locations(rows)
    grouped = {section: [] for section in SECTIONS}
    loops = {step["id"]: step["loop_id"] for step in steps}
    by_loop = {}
    preparation = {}
    for row in rows:
        location = places[row["id"]]
        selected = sections(row, location)
        for section in selected:
            grouped[section].append(row)
        loop = loops.get(location.get("step"))
        if loop and "main" in selected:
            by_loop.setdefault(loop, []).append(row)
        if not steps and row["kind"] == "auxiliary":
            key = row["actor"], row["status"]
            preparation[key] = {"actor": row["actor"], "status": row["status"], "run_id": row["id"],
                                "count": preparation.get(key, {}).get("count", 0) + 1}
    return {"sections": {key: counts(value) for key, value in grouped.items()},
            "loops": {key: counts(value) for key, value in by_loop.items()},
            "preparation": list(preparation.values())}, places


def activity(rows, places):
    main = next((row["id"] for row in reversed(rows)
                 if row["kind"] in {"core", "spirit", "dialogue", "branch"}), None)
    return [{**{key: value for key, value in row.items() if key != "usage"}, "location": places[row["id"]]} for row in rows
            if not row["consumed"] or row["status"] not in TERMINAL or row["id"] == main]


def page(service, session_id, *, section=None, step_id=None, loop_id=None, run_id=None,
         before=None, after=None, around=None, limit=10):
    if section is not None and section not in SECTIONS:
        raise ValueError("Unknown research Run section")
    if limit < 1 or limit > 100:
        raise ValueError("Run page size must be between 1 and 100")
    if sum(value is not None for value in (before, after, around)) > 1:
        raise ValueError("Select one Run page cursor")
    with read_snapshot(service.db):
        service.store.require("research_sessions", session_id)
        directory = trace_views.runs(service, session_id, include_usage=False, include_delegations=False)
        places = locations(directory)
        steps = service.store.all("SELECT id,loop_id FROM research_steps WHERE session_id=:session",
                                  {"session": session_id}) if loop_id else []
        loop_steps = {step["id"] for step in steps if step["loop_id"] == loop_id}
        matching = [row for row in directory
                    if (section is None or section in sections(row, places[row["id"]]))
                    and (step_id is None or places[row["id"]].get("step") == step_id)
                    and (loop_id is None or places[row["id"]].get("step") in loop_steps)
                    and (run_id is None or row["id"] == run_id)]
        positions = {row["id"]: index for index, row in enumerate(matching)}
        cursor = before or after or around
        if cursor is not None and cursor not in positions:
            raise ValueError("The selected Run is not in this history section")
        end = len(matching)
        if before:
            end = positions[before]
        elif around:
            end = positions[around] + 1
        start = max(0, end - limit)
        if after:
            start = positions[after] + 1
            end = min(len(matching), start + limit)
        selected = matching[start:end]
        identifiers = {row["id"] for row in selected}
        by_id = {row["id"]: row for row in directory}
        ancestors = {}
        for row in selected:
            parent = row.get("parent_run_id")
            if parent in by_id and parent not in identifiers:
                ancestors[parent] = {**by_id[parent], "location": places[parent]}
        items = trace_views.runs(service, session_id, run_ids=identifiers)
        for item in items:
            item["location"] = places[item["id"]]
        return {"items": items, "ancestors": list(ancestors.values()), "statistics": counts(matching),
                "start": start, "has_before": start > 0, "has_after": end < len(matching),
                "first_id": selected[0]["id"] if selected else None,
                "last_id": selected[-1]["id"] if selected else None}


def step_runs(service, session_id, step_id):
    directory = trace_views.runs(service, session_id, include_usage=False, include_delegations=False)
    places = locations(directory)
    selected = [row["id"] for row in directory if places[row["id"]].get("step") == step_id]
    return [{**row, "location": places[row["id"]]}
            for row in trace_views.runs(service, session_id, run_ids=selected)]
