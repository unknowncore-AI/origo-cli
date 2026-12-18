"""Read Memory-owned work from saved task observations and delivery receipts."""
import json
from inspect import Parameter, signature
from contextlib import ExitStack
from urllib.parse import quote, urlencode

from ..client import HarnessError
from ..loop_compat import metadata

LIMIT = 100
TERMINAL = {"completed", "partial", "failed", "cancelled", "timed_out"}


def batch_for(branch_id, batches):
    matches = [batch for batch in batches if branch_id in {batch["branch_id"], batch["batch_id"]}
               or branch_id.startswith(batch["batch_id"] + ":")
               or (batch["batch_id"] == batch["module"] + ":batch:0:0" and
                   (branch_id == batch["module"] or branch_id.startswith(batch["module"] + ":retry:")))]
    return max(matches, key=lambda batch: len(batch["batch_id"])) if matches else None


def attach(view, state):
    value = {**view, "child_work": state}
    if (view["status"] in {"running", "ready"} and not view.get("waiting_reason")
            and view.get("run_status") not in {"paused", "cancelled"}):
        if state["pending"]:
            value["waiting_reason"] = "child_work"
        elif any(not result["observed"] for result in state["results"]):
            value["waiting_reason"] = "child_results"
    return value


def _identity(task):
    return (sorted(branch["branch_id"] for branch in task["branches"]),
            (task.get("integration") or {}).get("branch_id"),
            {run["branch_id"]: run.get("run_id") or (run.get("trace_ref") or {}).get("run_id")
             for run in task["runs"]})


def _base(binding, origin, **values):
    return {"origin_run_id": origin, "batch_id": binding.get("batch_ids", {}).get(origin, binding.get("batch_id")),
            "scope": binding["scope"], "session_id": binding["session_id"], **values}


def _support(research, binding):
    limit, after = binding.get("child_limit", LIMIT), binding.get("child_after")
    if type(limit) is not int or not 1 <= limit <= LIMIT:
        raise ValueError("child_limit must be between 1 and 100")
    origins = ("SELECT jsonb_array_elements_text(CAST(:origins AS jsonb))"
               if research.db.dialect == "postgresql" else "SELECT value FROM json_each(:origins)")
    values = {"session": binding["session_id"], "origins": json.dumps(binding["run_ids"]), "limit": limit + 1}
    selection = f"session_id=:session AND origin_run_id IN ({origins})"
    if after is not None:
        marker = research.store.one(f"SELECT created_at,id FROM research_support_work WHERE {selection} AND id=:after",
                                    {**values, "after": after})
        if marker is None:
            raise ValueError("Unknown child cursor for this Memory job")
        selection += " AND (created_at>:created OR (created_at=:created AND id>:after))"
        values.update(created=marker["created_at"], after=marker["id"])
    rows = research.store.all(f"""SELECT * FROM research_support_work WHERE {selection}
        ORDER BY created_at,id LIMIT :limit""", values)
    kind = "memory" if binding["owner"] == "long_memory" else "spirit-memory"
    path = ("/v1/research/sessions/" + quote(binding["session_id"], safe="") + "/" + kind + "/jobs/"
            + quote(binding["job_id"], safe="") + "?" + urlencode({"child_limit": limit}))
    return rows[:limit], {"path": path, "has_more": len(rows) > limit,
                         "next_after": rows[limit - 1]["id"] if len(rows) > limit else None}


def _task(owner, work, binding):
    if work["kind"] == "ttcs":
        task = owner.status(work["task_id"])
        runs = task["runs"]
        waiting = next((run.get("waiting_reason") for run in runs
                        if run["status"] not in TERMINAL and run.get("waiting_reason")), None)
        return task, {"status": task["status"], "waiting_reason": waiting,
                      "run_ids": [run["run_id"] for run in runs if run.get("run_id")]}
    task = owner.tasks().get(work["task_id"], scope=binding["scope"], session_id=binding["session_id"])
    return task, {"status": task["status"], "waiting_reason": task.get("waiting_reason"),
                  "run_ids": [task["run_id"]] if task.get("run_id") else []}


def _observed_messages(research, binding):
    seen = set()
    for offset in range(0, len(binding["run_ids"]), 400):
        values = {"r" + str(i): run for i, run in enumerate(binding["run_ids"][offset:offset + 400])}
        names = ",".join(":" + name for name in values)
        rows = research.store.all(f"SELECT snapshot FROM research_runs WHERE id IN ({names})", values)
        for row in rows:
            snapshot = json.loads(row["snapshot"]) if row["snapshot"] else {}
            saved = snapshot.get("messages") or []
            end = max((i for i, message in enumerate(saved) if message["role"] == "assistant"), default=-1)
            seen.update(message["message_id"] for message in saved[:max(end, 0)])
    return seen


def read(application, binding, *, research=None):
    binding = metadata(binding)
    """No refresh/collect/observe calls: unavailable observations stay explicit."""
    from ..ttcs import TTCSService
    from ..knowledge import KnowledgeService
    from .child_records import receipts

    pending, results, unavailable = [], [], []
    origins = set(binding["run_ids"])
    truncated = False
    native_jobs = None
    with ExitStack() as stack:
        research = research or stack.enter_context(application.service())
        works, support_work = _support(research, binding)
        truncated = support_work["has_more"] or binding.get("child_after") is not None
        owners = {}
        for kind in {work["kind"] for work in works}:
            if not application.has_domain(kind):
                continue
            if kind == "ttcs":
                owners[kind] = TTCSService(application.db_target(kind), application.gateway)
            else:
                owners[kind] = KnowledgeService(None, state_path=application.db_target(kind), search_providers=())
                stack.callback(owners[kind].close)
        saved_results = receipts(research, works)
        for work in works:
            kind, task_id = work["kind"], work["task_id"]
            path = "/v1/research/" + ("ttcs/" if kind == "ttcs" else "knowledge/tasks/") + quote(task_id, safe="")
            if kind == "knowledge":
                path += "?" + urlencode({**binding["scope"], "session_id": binding["session_id"]})
            child = _base(binding, work["origin_run_id"], id=work["id"], kind=kind, task_id=task_id,
                          loop_id=work["loop_id"], detail_path=path)
            try:
                task, status = _task(owners[kind], work, binding)
            except KeyError:
                pending.append({**child, "status": "unknown", "waiting_reason": "observation_unavailable", "run_ids": []})
                continue
            child.update(status)
            if child["status"] not in TERMINAL or task.get("terminal") is False:
                pending.append(child)
                continue
            saved = saved_results.get(work["id"])
            receipt = saved["result"] if saved else None
            # A previous continuation's receipt is not the current task's result.
            if receipt and ((_identity(receipt) != _identity(task)) if kind == "ttcs" else
                            receipt.get("result_ref") != task.get("result_ref")):
                saved, receipt = None, None
            refs = ([run["trace_ref"] for run in (receipt or {}).get("runs", []) if run.get("trace_ref")]
                    if kind == "ttcs" else [])
            observed = bool(saved and saved["observed_at"])
            results.append({**child, "result_id": saved["id"] if saved else None,
                            "result_ref": (receipt or task).get("result_ref"), "trace_refs": refs,
                            "source_version": saved["source_version"] if saved else None,
                            "received": bool(saved and (saved["delivered_at"] or saved["observed_at"])),
                            "observed": observed,
                            "waiting_reason": None if observed else "awaiting_memory" if saved else "awaiting_receipt"})

        reader = getattr(application.gateway, "jobs", None)
        parameters = signature(reader).parameters if reader else {}
        filtered = "domain_id" in parameters or any(p.kind == Parameter.VAR_KEYWORD for p in parameters.values())
        if reader and filtered and binding["run_ids"]:
            native = {}
            try:
                page = reader(binding["scope"], binding["session_id"], domain_id=binding["domain"]["id"],
                              loop_id=binding["domain"].get("loop_id"), limit=LIMIT)
                selection = {**binding["scope"], "session_id": binding["session_id"],
                             "domain_id": binding["domain"]["id"], "limit": LIMIT, "outstanding_only": "false"}
                if binding["domain"].get("loop_id") is not None:
                    selection["loop_id"] = binding["domain"]["loop_id"]
                native_jobs = {"path": "/v1/jobs?" + urlencode(selection),
                               "has_more": page["has_more"], "next_after": page.get("next_after")}
                for item in [*page.get("active_executions", []), *page["items"]]:
                    if item["origin_run_id"] in origins:
                        native[item["execution_id"]] = item
                truncated = truncated or page["has_more"]
            except (HarnessError, OSError):
                unavailable.append("jobs")
            truncated = truncated or len(native) > LIMIT
            seen = None
            for execution_id, item in sorted(native.items())[:LIMIT]:
                receipt, delivery = item.get("receipt") or {}, item.get("delivery") or {}
                child = _base(binding, item["origin_run_id"], id=execution_id, kind="job", execution_id=execution_id,
                              run_ids=[item["origin_run_id"]], scope=item["scope"], domain=item["domain"],
                              status=receipt.get("status", "pending"), waiting_reason=None,
                              control=item.get("control"), detail_path="/v1/executions/" + quote(execution_id, safe=""))
                if child["status"] not in TERMINAL:
                    pending.append(child)
                    continue
                received = bool(delivery.get("delivered_to_run_id") in origins and not item.get("delivery_pending"))
                observed = False
                if received:
                    if seen is None:
                        seen = _observed_messages(research, binding)
                    observed = delivery.get("message_id") in seen
                results.append({**child, "delivery_id": delivery.get("delivery_id"),
                                "result_ref": None, "receipt": receipt, "received": received, "observed": observed,
                                "waiting_reason": None if observed else "awaiting_memory" if delivery else "awaiting_receipt"})
        elif binding["run_ids"]:
            unavailable.append("jobs_domain_filter" if reader else "jobs")
    return {"pending": pending, "results": results, "truncated": truncated, "unavailable": unavailable,
            "support_work": support_work,
            **({"native_jobs": native_jobs} if native_jobs is not None else {}),
            "ready": not (pending or truncated or unavailable or any(not result["observed"] for result in results))}
