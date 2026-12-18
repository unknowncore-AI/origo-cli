"""Pin selected native observations in the existing archive before they move."""
from aros_research.core.store import identity, now


def preserve(service, session_id, items):
    """Called in the Session transaction; no polling or alternate source store.

    A growing Run replaces its latest snapshot. All selected references from
    one native cut share the existing (run_id, revision) archive, including a
    request and its result. Already archived/organized sources keep their owner.
    """
    saved = {}

    def visit(value):
        if isinstance(value, list):
            for item in value:
                visit(item)
        elif isinstance(value, dict):
            run_id, revision = value.get("run_id"), value.get("revision")
            if (isinstance(run_id, str) and type(revision) is int and
                    not value.get("snapshot_id") and not value.get("continuation_job_id")):
                key = run_id, revision
                if key not in saved:
                    existing = service.store.one("""SELECT id FROM research_native_snapshots
                        WHERE session_id=:session AND run_id=:run AND revision=:revision""",
                        {"session": session_id, "run": run_id, "revision": revision})
                    if existing:
                        saved[key] = existing["id"]
                    else:
                        source = service.store.one("""SELECT snapshot FROM research_runs
                            WHERE id=:run AND session_id=:session AND revision=:revision AND snapshot IS NOT NULL""",
                            {"session": session_id, "run": run_id, "revision": revision})
                        if source is None:
                            raise ValueError("The selected native source is no longer available at its recorded revision")
                        saved[key] = identity("native")
                        service.db.execute("""INSERT INTO research_native_snapshots
                            (id,session_id,run_id,revision,snapshot,created_at)
                            VALUES(:id,:session,:run,:revision,:snapshot,:created)""",
                            {"id": saved[key], "session": session_id, "run": run_id, "revision": revision,
                             "snapshot": source["snapshot"], "created": now()})
                value["snapshot_id"] = saved[key]
            for item in value.values():
                visit(item)

    for item in items:
        visit(item["ref"])
        visit(item.get("parts", []))
