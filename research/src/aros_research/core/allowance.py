"""Bind Session work to one Harness allowance, including auxiliary Runs."""
from datetime import datetime, timedelta
from hashlib import sha256
import json

from aros_research.client import HarnessError
from aros_research.storage.locks import operation_lock
from aros_research.storage.sql import json_text
from .store import encode, identity


def initialize(db):
    from aros_research.database import migrate
    migrate(db, "research_0001")


def register(service, session_id):
    row = service.store.one("SELECT group_id FROM research_budget_groups WHERE session_id=:session", {"session": session_id})
    if row:
        return row["group_id"]
    group_id = identity("budget")
    session = service.store.require("research_sessions", session_id)
    service.db.execute("INSERT INTO research_budget_groups(session_id,group_id,owner_scope) VALUES(:session,:group,:scope)",
                       {"session": session_id, "group": group_id, "scope": session["scope"]})
    return group_id


def session_usage(service, session_id):
    session = service.store.require("research_sessions", session_id)
    group = service.store.one("""SELECT group_id,synced_revision,remote_revision
        FROM research_budget_groups WHERE session_id=:session""", {"session": session_id})
    if group:
        # Preparation registers the local identity before Worker creates the
        # Native group. Once observed, Native remains the accounting owner.
        preparing = group["synced_revision"] == 0 and group["remote_revision"] == 0 and not service.store.one("""
            SELECT 1 FROM research_runs WHERE session_id=:session
              AND (snapshot IS NOT NULL OR usage IS NOT NULL OR status NOT IN ('pending_create','cancelled'))
            LIMIT 1""", {"session": session_id})
        if not preparing:
            current = service.gateway.budget_group(group["group_id"], reference_prices=True)
            return {"session_id": session_id, "group_id": current["group_id"],
                    "max_total_tokens": current.get("max_total_tokens"), "usage": current["usage"]}
    return {"session_id": session_id, "group_id": group["group_id"] if group else None,
            "max_total_tokens": session["max_total_tokens"], "usage": service._usage(session_id)}


def sync(service, session_id):
    configuration = """SELECT g.*,s.max_total_tokens FROM research_budget_groups g
        JOIN research_sessions s ON s.id=g.session_id WHERE g.session_id=:session"""
    parameters = {"session": session_id}
    group = service.store.one(configuration, parameters)
    if group is None:
        with service.store.transaction(session_id):
            register(service, session_id)
            group = service.store.one(configuration, parameters)
    if group["synced_revision"] < group["revision"]:
        try:
            accepted = service.gateway.update_budget_group(group["group_id"], json.loads(group["owner_scope"]), group["max_total_tokens"],
                f"{group['group_id']}:configuration:{group['revision']}:{group['remote_revision']}",
                expected_revision=group["remote_revision"], session_id=session_id)
        except HarnessError as exc:
            if exc.status != 409:
                raise
            remote = service.gateway.budget_group(group["group_id"])
            with service.store.transaction(session_id):
                service.db.execute("""UPDATE research_budget_groups SET remote_revision=CASE
                    WHEN remote_revision>:revision THEN remote_revision ELSE :revision END WHERE session_id=:session""",
                    {"revision": remote["revision"], "session": session_id})
            return False
        with service.store.transaction(session_id):
            service.db.execute("""UPDATE research_budget_groups SET
                synced_revision=CASE WHEN synced_revision>:synced THEN synced_revision ELSE :synced END,
                remote_revision=CASE WHEN remote_revision>:remote THEN remote_revision ELSE :remote END
                WHERE session_id=:session""",
                {"synced": group["revision"], "remote": accepted["revision"], "session": session_id})
    rows = service.store.all("""SELECT r.id FROM research_runs r
        LEFT JOIN research_budget_members b ON b.run_id=r.id
        WHERE r.session_id=:session AND r.snapshot IS NOT NULL AND b.run_id IS NULL ORDER BY r.id""", {"session": session_id})
    if rows:
        ids = [row["id"] for row in rows]
        command = group["group_id"] + ":members:" + ":".join(ids)
        service.gateway.bind_budget_group(group["group_id"], ids, command)
        for run_id in ids:
            refresh_usage(service, run_id)
        with service.store.transaction(session_id):
            service.db.executemany("""INSERT INTO research_budget_members(run_id,group_id)
                VALUES(:run,:group) ON CONFLICT(run_id) DO NOTHING""",
                [{"run": row["id"], "group": group["group_id"]} for row in rows])
    candidates = """FROM research_runs r JOIN research_budget_members b ON b.run_id=r.id
        WHERE r.session_id=:session AND b.migrated=0 AND r.status NOT IN ('running','pending_create')
        AND NOT EXISTS (SELECT 1 FROM research_outbox o
            WHERE o.command_id=:group || ':migrate:' || r.id AND o.state='pending')"""
    parameters["group"] = group["group_id"]
    if not service.store.one("SELECT 1 " + candidates + " LIMIT 1", parameters):
        return True
    source_group = json_text(service.db.dialect, "r.control_data", "spec", "budget_group_id")
    snapshot_budget = json_text(service.db.dialect, "r.control_data", "snapshot", "spec", "budget")
    spec_budget = json_text(service.db.dialect, "r.control_data", "spec", "budget")
    with service.store.transaction(session_id):
        pending = service.store.all(f"""SELECT r.id,r.status,{source_group} AS source_group,
            COALESCE({snapshot_budget},{spec_budget},'{{}}') AS budget {candidates}""", parameters)
        for row in pending:
            command_id = f"{group['group_id']}:migrate:{row['id']}"
            if not row["source_group"]:
                budget = json.loads(row["budget"])
                if budget.get("max_total_tokens") is not None and row["status"] not in {"completed", "cancelled", "failed"}:
                    service.store.enqueue(session_id, row["id"], "budget",
                        {"changes": {"max_total_tokens": None}, "migration_group_id": group["group_id"]}, command_id)
                    continue
            service.db.execute("UPDATE research_budget_members SET migrated=1 WHERE run_id=:run", {"run": row["id"]})
    return True


def model_usage(summary):
    """Expose quantities to research tools; keep attempt identities in the ledger."""
    if summary is None:
        return None
    result = {key: value for key, value in summary.items()
              if key.endswith(("_tokens", "_attempt_count")) or key == "run_count"}
    for name in ("unknown", "in_flight"):
        count, identifiers = name + "_attempt_count", name + "_attempt_ids"
        result[count] = len(summary[identifiers]) if identifiers in summary else summary.get(count, 0)
    if "unknown_runs" in summary:
        result["unknown_run_count"] = len(summary["unknown_runs"])
    return result


def usage_projection(summary):
    result = {"known_input_tokens": summary["known_input_tokens"],
              "known_output_tokens": summary["known_output_tokens"],
              "known_total_tokens": summary["known_total_tokens"],
              "unknown_attempt_ids": summary.get("unknown_attempt_ids", []),
              "in_flight_attempt_ids": summary.get("in_flight_attempt_ids", [])}
    if isinstance(summary.get("total_tokens"), int):
        result.update(input_tokens=summary["known_input_tokens"], output_tokens=summary["known_output_tokens"],
                      total_tokens=summary["total_tokens"])
    if "costs" in summary:
        result["costs"] = summary["costs"]
    for key in ("known_cache_read_tokens", "known_cache_write_tokens",
                "cache_read_unknown_attempt_count", "cache_write_unknown_attempt_count"):
        if key in summary:
            result[key] = summary[key]
    if "work" in summary:
        result["work"] = ({key: value for key, value in summary["work"].items() if key != "messages"}
                          if summary["work"] is not None else None)
    return result


def usage_at(summary, as_of):
    work = (summary or {}).get("work")
    if not work or not as_of:
        return summary
    try:
        observed = datetime.fromisoformat(work["as_of"])
        current = datetime.fromisoformat(as_of)
        delta = (current - observed) // timedelta(milliseconds=1)
        if delta < 0:
            return summary
        projected = {**work, "as_of": as_of}
        if work.get("started_at") and not work.get("finished_at") and work.get("elapsed_ms") is not None:
            elapsed = (current - datetime.fromisoformat(work["started_at"])) // timedelta(milliseconds=1)
            if elapsed >= 0:
                projected["elapsed_ms"] = elapsed
        if work.get("active_since") and work.get("active_ms") is not None:
            projected["active_ms"] = work["active_ms"] + delta
    except (KeyError, TypeError, ValueError):
        return summary
    return {**summary, "work": projected}


def refresh_usage(service, run_id):
    target = service.db.target
    path = target.local_path.with_suffix(".run-usage") / sha256(run_id.encode()).hexdigest()
    with operation_lock(target, path, "research-run-usage", run_id, database=service.db) as check:
        summary = service.gateway.usage(run_id)
        run = service.store.one("SELECT session_id,usage FROM research_runs WHERE id=:id", {"id": run_id})
        usage = usage_projection(summary)
        as_of = (usage.get("work") or {}).get("as_of")
        previous = json.loads(run["usage"]) if run["usage"] else None
        if usage_at(previous, as_of) != usage:
            with service.store.transaction(run["session_id"]):
                check()
                service.db.execute("UPDATE research_runs SET usage=:usage WHERE id=:id", {"usage": encode(usage), "id": run_id})
    return summary
