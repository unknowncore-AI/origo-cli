"""Read observer Runs through their existing human and continuation owners."""
from __future__ import annotations

from ..database import transaction
from ..human_identity import current_user_id


def visible_runs(application, service, session_id, run_ids):
    """Return requested IDs owned by this human, plus this Session's Progress.

    Session/project membership is checked by the caller's existing access route.
    Organizer ownership follows the continuation Run binding, never a name or a
    model-provided domain label. Unknown and other humans' Runs remain absent.
    """
    requested = list(dict.fromkeys(run_ids))
    decisions, parents, visited = {}, {}, set()
    pending = set(requested)
    human = current_user_id() or ""
    continuation = application.has_domain("continuation") if pending else False
    while pending:
        visited.update(pending)
        values = {f"run{index}": value for index, value in enumerate(sorted(pending))}
        names = ",".join(":" + key for key in values)
        rows = service.store.all(f"""SELECT r.run_id,r.session_id,r.role,
                m.id AS message_id,m.human_user_id FROM research_observer_runs r
            LEFT JOIN research_observer_copilot_messages m
                ON m.id=r.owner_id AND m.run_id=r.run_id AND m.session_id=r.session_id
            WHERE r.run_id IN ({names})""", values)
        for row in rows:
            decisions[row["run_id"]] = row["session_id"] == session_id and (
                row["role"] == "progress" or row["role"] == "copilot" and row["message_id"] is not None
                and (row["human_user_id"] or "") == human)
        unresolved = pending - decisions.keys()
        if unresolved and continuation:
            values = {f"run{index}": value for index, value in enumerate(sorted(unresolved))}
            names = ",".join(":" + key for key in values)
            with transaction(application.db_target("continuation")) as db:
                rows = db.execute(f"""SELECT a.run_id,j.run_id AS source_run_id
                    FROM auxiliary_runs a JOIN continuation_jobs j ON a.owner=('continuation:' || j.job_id)
                    WHERE a.branch_id='organize' AND a.run_id IN ({names})""", values).fetchall()
            parents.update({row["run_id"]: row["source_run_id"] for row in rows})
        for run_id in unresolved - parents.keys():
            decisions[run_id] = False
        pending = {parents[run_id] for run_id in unresolved if run_id in parents} - visited

    def permitted(run_id):
        path = set()
        while run_id in parents and run_id not in path:
            path.add(run_id)
            run_id = parents[run_id]
        return decisions.get(run_id, False)

    return [run_id for run_id in requested if permitted(run_id)]


def require_run(application, service, session_id, run_id):
    if not visible_runs(application, service, session_id, [run_id]):
        raise KeyError(run_id)
