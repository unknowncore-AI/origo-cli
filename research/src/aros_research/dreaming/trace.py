"""Dreaming Run identities; native transcripts remain in Harness."""
from ..database import transaction
from ..storage.sql import json_bool, json_int, json_text


def index(job):
    return {"schema": "dreaming-task-trace.v1",
            **{key: job[key] for key in ("job_id", "scope", "topic", "question", "source_cuts",
                "status", "base_ref", "mature_refs", "publication_ref", "owner_feedback")},
            "workspace": job["trace"]["workspace"],
            "runs": [{key: value for key, value in run.items()
                      if key not in {"revision", "event_cursor", "events_complete", "waiting_reason"}}
                     for run in job["trace"]["runs"]]}


def runs(path, job_id):
    owner = "dreaming:" + job_id
    with transaction(path) as db:
        fields = ",".join(f"{json_text(db.dialect, 'r.control_data', 'snapshot', key)} AS {key}"
                          for key in ("status", "waiting_reason"))
        fields += "," + ",".join(f"{json_int(db.dialect, 'r.control_data', 'snapshot', key)} AS {key}"
                                 for key in ("revision", "last_event_seq"))
        fields += f",{json_text(db.dialect, 'r.control_data', 'spec', 'working_directory')} AS working_directory"
        cancelled = json_bool(db.dialect, "r.control_data", "observations", "cancelled_before_create")
        rejected = json_bool(db.dialect, "r.control_data", "observations", "rejected_before_create")
        selected = (f"r.rowid AS position,r.run_id,r.branch_id,r.cursor,r.snapshot IS NOT NULL AS native_created,"
                    f"{fields},{cancelled} AS cancelled,{rejected} AS rejected")
        direct = db.execute(f"SELECT {selected},NULL AS source_run_id FROM auxiliary_runs r WHERE r.owner=:owner ORDER BY r.rowid",
                            {"owner": owner}).fetchall()
        organizers = db.execute(f"""SELECT {selected},c.run_id AS source_run_id
            FROM auxiliary_runs r JOIN continuation_jobs c ON r.owner='continuation:' || c.job_id
            JOIN auxiliary_runs parent ON parent.run_id=c.run_id
            WHERE parent.owner=:owner ORDER BY r.rowid""", {"owner": owner}).fetchall()
    values = []
    for row in sorted([*direct, *organizers], key=lambda row: row["position"]):
        created = bool(row["native_created"])
        item = {"run_id": row["run_id"] if created else None, "branch_id": row["branch_id"],
                "status": row["status"] or ("cancelled" if row["cancelled"] else "failed" if row["rejected"] else "pending"),
                "working_directory": row["working_directory"] or ".",
                "revision": row["revision"] or 0, "event_cursor": row["cursor"],
                "events_complete": bool(row["cancelled"] or row["rejected"]) or created and row["cursor"] >= row["last_event_seq"],
                "waiting_reason": row["waiting_reason"]}
        if not created:
            item["planned_run_id"] = row["run_id"]
        if row["source_run_id"]:
            item.update(source_run_id=row["source_run_id"], branch_id="context:" + row["branch_id"])
        values.append(item)
    return values
