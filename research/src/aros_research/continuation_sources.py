"""Select closed groups from the stopped Run without executing a model."""
from .context.capacity import input_limit
from .source_tools import name, read_call
from .ttcs._runs import encode


def select_groups(snapshot, model, candidates, retained, measure):
    """Make space for further work, keeping recent native results together.

    Prefer old actions over user input and existing memory. Size in serialized
    bytes ranks groups only. It is never used as a provider token count.
    """
    spec = snapshot["spec"]
    limit, _ = input_limit(model, spec.get("context_policy"))
    sizes = [len(encode(group).encode()) for group in candidates]
    total = sum(sizes)
    # A context error may carry no usable token count. Reclaim half of the
    # movable history in that case, so one short turn cannot trigger a loop.
    reclaim = total // 2
    measured = measure(model, snapshot["messages"], spec.get("tools", [])) if limit else None
    if measured and measured["measure"] in {"estimated", "exact"} and measured["tokens"] > limit:
        observed = measured["tokens"]
        size = len(encode(snapshot["messages"]).encode())
        reclaim = max(reclaim, size * (observed - limit) // observed)

    def priority(pos):
        first = candidates[pos][0]
        return first["role"] == "user" and first["message_id"] not in retained

    selected = set()
    for pos in sorted(range(len(candidates)), key=priority):
        selected.add(pos)
        reclaim -= sizes[pos]
        if reclaim <= 0:
            break
    return [group for pos, group in enumerate(candidates) if pos in selected]


def archive_text(snapshot, job_id):
    spec = snapshot["spec"]
    tools = spec.get("tools", [])
    if spec.get("allowed_tools") is not None:
        tools = [tool for tool in tools if tool["name"] in spec["allowed_tools"]]
    ref = {"kind": "native_observation", "run_id": spec["run_id"],
           "revision": snapshot["revision"], "continuation_job_id": job_id}
    if spec.get("domain", {}).get("session_id") and any(t["name"] == name(tools) for t in tools):
        return ("Earlier context — " + read_call(tools) + " lists messages. "
                "Add message_id to read an original. " + encode(ref))
    return "Earlier context — " + encode(ref)
