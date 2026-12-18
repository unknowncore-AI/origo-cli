"""Continue invalid candidates in their existing job and cumulative allowance."""
from copy import deepcopy
import json

from aros_research.database import transaction
from aros_research.ttcs._runs import Conflict, NotReady, RunBindings, digest, encode


SCHEMA = "dreaming-draft-continuation.v1"


def intent(binding):
    if not binding["branch_id"].startswith("draft:"):
        return None
    spec = json.loads(binding["spec"])
    return json.loads(spec["messages"][-1]["content"][0]["text"])


def _candidate(snapshot):
    content = (snapshot.get("result") or {}).get("content", [])
    text = "\n".join(block["text"] for block in content if block.get("type") == "text").strip()
    try:
        value = json.loads(text)
    except ValueError:
        return text
    if isinstance(value, dict) and all(isinstance(value.get(key), str) for key in ("summary", "working_memory")):
        return {key: value[key] for key in ("summary", "working_memory")}
    return value


def _blocked(service, job, binding, reason):
    with transaction(service.path, write=True, owner=("dreaming-job", job["job_id"])) as db:
        current = db.execute("SELECT run_id FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid DESC LIMIT 1",
                             {"owner": "dreaming:" + job["job_id"]}).fetchone()
        if current["run_id"] != binding["run_id"]:
            return
        db.execute("""UPDATE dreaming_jobs SET status='needs_revision',error=:error
            WHERE job_id=:job AND draft_revision=:revision AND status IN ('invalid_output','needs_revision')""",
            {"job": job["job_id"], "revision": job["draft_revision"], "error": reason})


def repair(service, job_id, *, command_id, expected_draft_revision, feedback="", author="human"):
    if not isinstance(command_id, str) or not command_id.strip() or not isinstance(feedback, str) or not author.strip():
        raise ValueError("Draft repair requires command_id, author and textual feedback")
    if type(expected_draft_revision) is not int or expected_draft_revision < 0:
        raise ValueError("Select the current nonnegative draft revision")
    owner, branch = "dreaming:" + job_id, "draft:" + digest(command_id)
    request = {"command_id": command_id, "draft_revision": expected_draft_revision, "feedback": feedback, "author": author}
    bindings = service.runs.rows(owner)
    existing = next((row for row in bindings if row["branch_id"] == branch), None)
    if existing:
        if intent(existing)["request"] != request:
            raise Conflict("Draft repair command already identifies different feedback or revision")
        if service.get(job_id)["status"] != "cancelled" and service.recovery._control(job_id)["operation"] not in {"pause", "cancel"}:
            service.runs.flush(owner)
        return service.get(job_id)
    job = service.get(job_id)
    if job["status"] in {"ready", "published"}:
        return job
    if job["status"] not in {"invalid_output", "needs_revision"}:
        raise NotReady("Draft repair requires an invalid completed candidate")
    if job["draft_revision"] != expected_draft_revision:
        raise Conflict("Draft revision changed before repair")
    control = service.recovery._control(job_id)
    if control["operation"] in {"pause", "cancel"}:
        return job
    binding = bindings[-1]
    if not job["run"]["events_complete"]:
        service.runs.refresh(owner)
        return service.get(job_id)
    snapshot = service.runs.gateway.get(binding["run_id"])
    if snapshot["status"] != "completed":
        raise NotReady("Only a completed Run can supply an invalid candidate")
    try:
        candidate = service._parse_draft((snapshot.get("result") or {}).get("content", []))
    except ValueError as error:
        job = {**job, "error": str(error)}
    else:
        return service.set_draft(job_id, **candidate, expected_revision=expected_draft_revision,
                                 author="harness:" + binding["run_id"])
    previous = intent(binding)
    if previous and not feedback:
        source = next(row for row in bindings if row["run_id"] == previous["source_run_id"])
        if _candidate(snapshot) == _candidate(json.loads(source["snapshot"])):
            _blocked(service, job, binding, "Draft continuation returned the same invalid candidate; retained for revision")
            return service.get(job_id)
    spec = deepcopy(snapshot["spec"])
    budget = deepcopy(spec["budget"])
    if budget.get("max_turns") is not None:
        budget["max_turns"] -= snapshot["turn_count"]
        if budget["max_turns"] <= 0:
            _blocked(service, job, binding, "The existing Run turn allowance is exhausted; the complete draft is retained")
            return service.get(job_id)
    if budget.get("max_total_tokens") is not None:
        usage = service.runs.gateway.usage(binding["run_id"])
        spent = usage.get("total_tokens")
        if type(spent) is not int:
            _blocked(service, job, binding, "Final usage is unknown; cannot renew the finite Run allowance for draft continuation")
            return service.get(job_id)
        budget["max_total_tokens"] -= spent
        if budget["max_total_tokens"] <= 0:
            _blocked(service, job, binding, "The existing Run token allowance is exhausted; the complete draft is retained")
            return service.get(job_id)
    migration = None
    if not spec.get("budget_group_id"):
        group = "dreaming-budget-" + digest([spec["scope"], job_id])
        migration = {"group_id": group, "run_id": binding["run_id"],
                     "max_total_tokens": spec["budget"].get("max_total_tokens"), "command_id": group}
        spec["budget_group_id"] = group
    original = json.loads(bindings[0]["spec"])
    source = next(item for item in original["messages"] if item["message_id"] == bindings[0]["run_id"] + ":sources")
    context = json.loads(source["content"][0]["text"])
    limit = context.get("summary_injection_limit_tokens", service._injection_limit(job["scope"]))
    correction = {"schema": SCHEMA, "job_id": job_id, "source_run_id": binding["run_id"], "request": request,
        "error": job["error"], "summary_target_tokens": context.get("summary_target_tokens", limit), "summary_injection_limit_tokens": limit,
        "budget_measure": service.measure,
        "instruction": "Continue the same research-memory job using the saved evidence and completed tool observations. "
            "Return one JSON object with complete summary and working_memory strings. Repair the reported validation "
            "failure while preserving detailed reasoning, conditions and unresolved work. The summary token target "
            "is a writing preference, not a publication limit; complete summary and working_memory may exceed it. "
            "Consumers use bounded shared context and expandable references. Do not truncate either field or repeat completed operations."}
    if migration:
        correction["budget_migration"] = migration
    if job["draft"] is not None and job["draft"] != _candidate(snapshot):
        correction["current_draft"] = job["draft"]
    routes = [spec["model"], *spec.get("fallback_models", [])]
    index = snapshot.get("model_index", 0)
    spec.update(run_id="dreaming-repair-" + digest([job_id, command_id]), budget=budget,
                model=routes[index], fallback_models=routes[index + 1:], messages=deepcopy(snapshot["messages"]))
    spec["domain"]["kind"] = "research_task"
    spec["messages"].append({"message_id": spec["run_id"] + ":draft-repair", "role": "user",
                             "content": [{"type": "text", "text": encode(correction)}]})
    with transaction(service.path, write=True, owners=[("dreaming-job", job_id), ("auxiliary-owner", owner)]) as db:
        existing = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner AND branch_id=:branch",
                              {"owner": owner, "branch": branch}).fetchone()
        if existing:
            if intent(existing)["request"] != request:
                raise Conflict("Draft repair command already identifies different feedback or revision")
        else:
            live = db.execute("SELECT status,draft_revision FROM dreaming_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
            current = db.execute("SELECT run_id FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid DESC LIMIT 1",
                                 {"owner": owner}).fetchone()
            held = db.execute("SELECT seq FROM dreaming_context_controls WHERE job_id=:job ORDER BY seq DESC LIMIT 1",
                              {"job": job_id}).fetchone()
            if (live["status"] not in {"invalid_output", "needs_revision"} or live["draft_revision"] != expected_draft_revision
                    or current["run_id"] != binding["run_id"] or (held["seq"] if held else 0) != control["seq"]):
                raise Conflict("Dreaming candidate or control changed before repair admission")
            from ..context.measurement import needs_initial_refresh
            RunBindings.reserve(db, owner, branch, spec, initial_context_refresh=needs_initial_refresh(spec))
            db.execute("UPDATE dreaming_jobs SET status='running',error=NULL WHERE job_id=:job", {"job": job_id})
    service.runs.flush(owner)
    return service.get(job_id)
