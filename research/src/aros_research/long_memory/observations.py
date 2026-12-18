"""Select pending receipts for the existing shared RunBindings observer."""
from aros_research.ttcs._runs import RunBindings, transaction
from aros_research.ttcs.run_projection import pending_projection as pending_run


class PendingRuns(RunBindings):
    """Reuse shared event/usage delivery; only change its indexed row selection."""

    def __init__(self, bindings):
        self.path, self.gateway = bindings.path, bindings.gateway

    def rows(self, owner):
        with transaction(self.path) as db:
            rows = db.execute(f"""SELECT r.* FROM auxiliary_runs r WHERE r.owner=:owner AND (
                {pending_run(db.dialect, control='r.control_data', cursor='r.cursor')} OR EXISTS(
                    SELECT 1 FROM long_memory_batches b WHERE 'long-memory:'||b.job_id=r.owner
                    AND b.branch_id=r.branch_id AND b.split=0 AND b.output IS NULL AND b.error IS NULL))
                ORDER BY r.rowid""", {"owner": owner}).fetchall()
        return [dict(row) for row in rows]
