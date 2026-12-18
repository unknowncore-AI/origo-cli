"""Recover recorded v08 loop boundaries; label missing history explicitly."""
import re

from .legacy_continuation_runs import ident, stamp


def loops(material, source):
    metadata, steps = material["legacy_metadata"], material["steps"]
    saved = sorted((int(match[1]), int(value)) for key, value in metadata.items()
                   if (match := re.fullmatch(r"cycle_(\d+)_started_step", key)))
    last = len(steps)
    if any(start < 1 or start > last + 1 for _, start in saved):
        raise ValueError("Recorded Loop boundary is outside the original Step ledger")
    if any(b[1] < a[1] for a, b in zip(saved, saved[1:])):
        raise ValueError("Recorded Loop boundaries move backwards")
    count = int(metadata["cycle_count"]) if "cycle_count" in metadata else None
    if count is not None and saved and saved[-1][0] != count:
        raise ValueError("Current Loop has no matching saved boundary; source reconciliation is required")
    boundaries = saved[:]
    if not boundaries or boundaries[0][1] > 1:
        boundaries.insert(0, (None, 1))
    goals = [material["original_goal"]]
    result = []
    for ordinal, (old_number, start) in enumerate(boundaries, 1):
        prefix = f"cycle_{old_number}_"
        raw = {key: value for key, value in metadata.items() if old_number is not None and key.startswith(prefix)}
        goal = raw.get(prefix + "goal")
        if goal and goal != goals[-1]:
            goals.append(goal)
        end = boundaries[ordinal][1] - 1 if ordinal < len(boundaries) else last
        saved_end = raw.get(prefix + "ended_step")
        if saved_end is not None and int(saved_end) != end:
            raise ValueError("Recorded Loop end conflicts with its Step boundary")
        members = [step for step in steps if start <= step["ordinal"] <= end]
        first_time = members[0]["source_record"].get("started_at") if members else None
        tail = members[-1] if members else {}
        relay = (tail.get("meta_trace") or {}).get("Cell-Relay", {})
        result.append({"id": ident(source, "cycle", old_number if old_number is not None else "unknown-prefix"),
            "ordinal": ordinal, "source_loop": old_number, "start_step": start, "end_step": end,
            "goal_revision": len(goals), "created_at": stamp(raw.get(prefix + "started_at", first_time)),
            "next_role": relay.get("rx_agent", tail.get("role", "Agent1")),
            "next_phase": relay.get("rx_stage", tail.get("phase", "Explore")),
            "boundary_source": "saved" if old_number is not None else "unknown_history_boundary",
            "source_record": raw})
    if material["goal"] != goals[-1]:
        goals.append(material["goal"])
    material["goal_versions"] = goals
    # Only the current boundary adopts the latest retained human goal. Older
    # in-loop revisions cannot be invented from the current metadata value.
    result[-1]["goal_revision"] = len(goals)
    return result


def step_loop(records, ordinal):
    return next(c for c in reversed(records) if c["start_step"] <= ordinal)
