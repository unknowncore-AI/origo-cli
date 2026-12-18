"""Close a finite Progress update through its actual native Run."""
from __future__ import annotations

import json

from aros_research.client import HarnessError
from aros_research.core.service import TERMINAL
from aros_research.core.store import encode
from aros_research.observers import runs
from .context import OUTPUT_TOKENS


def policy(*, explanations_only=False, output_tokens=OUTPUT_TOKENS):
    output = "the requested Step Summaries" if explanations_only else "this Progress update"
    response = "only step_explanations" if explanations_only else "the fields requested by this task"
    return {
        "last_work_instructions": (
            f"Finish {output} from the supplied research and completed reads. "
            "Resolve an essential gap in one final read batch if needed, then return "
            "the complete JSON described in this task's output instructions. "
            "Include all requested Step/language pairs within the output allowance."
        ),
        "final_response_instructions": (
            f"Return one complete JSON object with {response}, following this task's "
            "output instructions and targets. Use the available "
            "research and do not call tools."
        ),
        "final_turns": 2,
        "context_reserve_tokens": output_tokens,
    }


def _save_close(service, job, command):
    with service.store.transaction(job["session_id"]):
        row = service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run",
                                {"run": job["run_id"]})
        checkpoint = json.loads(row["checkpoint"])
        if command is None:
            checkpoint.pop("progress_budget_close", None)
        else:
            checkpoint["progress_budget_close"] = command
        service.db.execute("UPDATE research_observer_runs SET checkpoint=:checkpoint WHERE run_id=:run",
                           {"checkpoint": encode(checkpoint), "run": job["run_id"]})


def close_budget_wait(service, job, outcome, handlers):
    """Retire exhausted work, preserving the cause across a lost cancel receipt."""
    row = service.store.one("SELECT checkpoint FROM research_observer_runs WHERE run_id=:run",
                            {"run": job["run_id"]})
    command = json.loads(row["checkpoint"]).get("progress_budget_close")
    if command is None:
        if outcome["status"] != "waiting" or outcome.get("waiting_reason") != "budget":
            return outcome, None
        command = {"command_id": f"progress-budget:{job['id']}:{outcome['revision']}",
                   "expected_revision": outcome["revision"],
                   "error": outcome.get("error") or {"message": "Progress reached its Run budget."}}
        _save_close(service, job, command)
    if outcome["status"] not in TERMINAL:
        # A later pause, budget change or input must not inherit this cancellation.
        if outcome["revision"] != command["expected_revision"]:
            _save_close(service, job, None)
            return outcome, None
        try:
            service.gateway.control(job["run_id"], "cancel", command["command_id"],
                                    expected_revision=command["expected_revision"])
        except HarnessError as exc:
            if exc.status != 409:
                raise
            _save_close(service, job, None)
            return runs.advance(service, job["run_id"], handlers), None
        outcome = runs.advance(service, job["run_id"], handlers)
    return outcome, command["error"] if outcome["status"] == "cancelled" else None
