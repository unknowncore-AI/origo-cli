"""Route finished background work to a continuing Main through Harness receipts."""
import json

from .client import HarnessError
from .storage.sql import json_text
from .support_parent import MEMORY_ACTORS
from .preparatory_work import first_loop, includes, loop_filter

# CreateRunRequest.initial_job_deliveries and the Host's per-boundary delivery contract.
INITIAL_DELIVERY_LIMIT = 16
CONTINUING_DELIVERY_LIMIT = 4


def _main_origin(service, session_id, loop_id, run_id):
    origin = service.store.one("SELECT status,spec,actor FROM research_runs WHERE id=:run AND session_id=:session",
                               {"run": run_id, "session": session_id})
    return (origin and origin["actor"] not in MEMORY_ACTORS and origin["status"] in {"completed", "failed", "cancelled"}
            and includes(service, session_id, loop_id, json.loads(origin["spec"])["domain"].get("loop_id")))


def _outstanding(service, session_id, loop_id):
    reader = getattr(service.gateway, "jobs", None)
    if reader is None:
        return
    scope = json_text(service.db.dialect, "control_data", "spec", "scope")
    loop = json_text(service.db.dialect, "control_data", "spec", "domain", "loop_id")
    selected = loop_filter(service, session_id, loop_id, loop)
    scopes = service.store.all(f"""SELECT DISTINCT {scope} AS scope FROM research_runs
        WHERE session_id=:session AND {selected}""",
        {"session": session_id, "loop": loop_id})
    for source in scopes:
        after = None
        while True:
            page = reader(json.loads(source["scope"]), session_id,
                          loop_id=None if first_loop(service, session_id, loop_id) else loop_id,
                          outstanding_only=True, after=after)
            yield from page["items"]
            if not page["has_more"]:
                break
            after = page["next_after"]


def _unapplied(service, session_id, loop_id, jobs):
    """The inbox omits claimed results. A new Step already has the outstanding jobs."""
    for item in jobs:
        delivery = item.get("delivery") or {}
        target = delivery.get("delivered_to_run_id")
        if not target or not item.get("delivery_pending"):
            continue
        recipient = service.store.one("SELECT status FROM research_runs WHERE id=:run AND session_id=:session",
                                       {"run": target, "session": session_id})
        if (recipient and recipient["status"] in {"completed", "failed", "cancelled"}
                and _main_origin(service, session_id, loop_id, item["origin_run_id"])):
            yield delivery["delivery_id"]


def pending(service, session_id, *, limit=INITIAL_DELIVERY_LIMIT, work=None):
    reader = getattr(service.gateway, "job_inbox", None)
    if reader is None:
        return []
    after, selected = 0, []
    session = service.store.one("SELECT current_loop FROM research_sessions WHERE id=:id", {"id": session_id})
    if session is None:
        return []
    loop_id = session["current_loop"]
    while len(selected) < limit:
        page = reader(session_id, after=after, limit=limit)
        for item in page["items"]:
            if _main_origin(service, session_id, loop_id, item["origin_run_id"]):
                selected.append(item["delivery_id"])
                if len(selected) == limit:
                    break
        if not page["has_more"]:
            break
        after = page["next_after"]
    if len(selected) < limit:
        jobs = work["jobs"] if work and work["loop_id"] == loop_id else _outstanding(service, session_id, loop_id)
        for delivery_id in _unapplied(service, session_id, loop_id, jobs):
            if delivery_id not in selected:
                selected.append(delivery_id)
                if len(selected) == limit:
                    break
    return selected


def deliver(service, session_id):
    target = service.store.one("""SELECT id FROM research_runs WHERE session_id=:session AND consumed=0
        AND kind IN ('core','spirit','dialogue') AND status IN ('ready','running','waiting','paused')
        ORDER BY CASE kind WHEN 'core' THEN 0 WHEN 'spirit' THEN 1 ELSE 2 END,created_at DESC LIMIT 1""", {"session": session_id})
    if target is None:
        return
    for delivery_id in pending(service, session_id, limit=CONTINUING_DELIVERY_LIMIT):
        try:
            service.gateway.deliver_job_result(delivery_id, target["id"], f"job-result:{delivery_id}:{target['id']}")
        except HarnessError as error:
            if error.status != 409:
                raise
            snapshot = service.gateway.get(target["id"])
            if snapshot["status"] not in {"completed", "failed", "cancelled"}:
                raise
            # The selected Main finished after selection. The unclaimed result
            # remains in Harness for the next Main; no completed Run is revived.
            from .core.dispatch import observe
            observe(service, snapshot)
            return


def memory_children(service, binding, snapshot, *, held=False):
    """Keep native work with the original Memory batch through its successors."""
    reader = getattr(service.gateway, "jobs", None)
    if reader is None:
        return {"pending": [], "initial_job_deliveries": []}
    run_ids, run_id = set(binding["run_ids"]), snapshot["spec"]["run_id"]
    terminal = {"completed", "failed", "cancelled"}
    pending, deliveries, after = {}, [], None
    while True:
        page = reader(snapshot["spec"]["scope"], binding["session_id"],
                      loop_id=snapshot["spec"]["domain"].get("loop_id"), outstanding_only=True, after=after)
        for item in page.get("active_executions", []):
            if item["origin_run_id"] in run_ids:
                pending[item["execution_id"]] = {"execution_id": item["execution_id"], "state": "executing"}
        for item in page["items"]:
            if item["origin_run_id"] not in run_ids:
                continue
            execution_id = item["execution_id"]
            receipt, delivery = item.get("receipt") or {}, item.get("delivery")
            if receipt.get("status") not in {*terminal, "timed_out"} or not delivery:
                pending[execution_id] = {"execution_id": execution_id,
                    "state": receipt.get("status", "awaiting_receipt")}
                continue
            pending.pop(execution_id, None)
            if delivery.get("delivered_to_run_id") and not item.get("delivery_pending"):
                continue
            if held:
                pending[execution_id] = {"execution_id": execution_id, "state": "awaiting_memory"}
                continue
            ident = delivery["delivery_id"]
            if snapshot["status"] in terminal:
                if len(deliveries) < INITIAL_DELIVERY_LIMIT:
                    deliveries.append(ident)
            else:
                try:
                    service.gateway.deliver_job_result(ident, run_id, f"memory-job-result:{ident}:{run_id}")
                except HarnessError as error:
                    if error.status != 409 or service.gateway.get(run_id)["status"] not in terminal:
                        raise
        if not page["has_more"]:
            break
        after = page["next_after"]
    return {"pending": list(pending.values()), "initial_job_deliveries": deliveries}
