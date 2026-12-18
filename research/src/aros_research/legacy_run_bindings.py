"""Rebuild Host directory ownership from exact, durable auxiliary Run bindings."""
from contextlib import closing
import json
import logging

import sqlalchemy as sa

from .database import connect
from .storage.sql import json_text

LOG = logging.getLogger(__name__)


# These are auxiliary owners, not Run name conventions or current Session scopes.
SOURCES = {
    "ttcs": (("auxiliary_runs", "run_id", "spec", "owner<>''"),),
    "dreaming": (("auxiliary_runs", "run_id", "spec", "owner<>''"),),
    "continuation": (("auxiliary_runs", "run_id", "spec", "owner<>''"),),
    "long_memory": (("auxiliary_runs", "run_id", "spec", "owner<>''"),),
    "knowledge": (("auxiliary_runs", "run_id", "spec", "owner<>''"),
                  ("knowledge_tasks", "run_id", "spec_json", "task_id<>''")),
    "research": (("research_runs", "id", "spec", "kind='auxiliary'"),),
}


def attach(application):
    gateway = getattr(application, "gateway", None)
    configure = getattr(gateway, "set_research_binding_source", None)
    if not callable(configure):
        return None
    source = LegacyRunBindings(application)
    configure(source)
    return source


class LegacyRunBindings:
    def __init__(self, application, *, page_size=100):
        if type(page_size) is not int or page_size < 1:
            raise ValueError("Binding page size must be positive")
        self.app, self.gateway, self.page_size = application, application.gateway, page_size

    @staticmethod
    def _select(db, table, key, spec, owned, *, after="", run_id=None, limit=100):
        column, path = ("control_data", ("spec",)) if table in {"research_runs", "auxiliary_runs"} else (spec, ())
        kind = json_text(db.dialect, column, *path, "domain", "kind")
        owner = json_text(db.dialect, column, *path, "domain", "id")
        scope = json_text(db.dialect, column, *path, "scope")
        selection = f"{key}=:run" if run_id is not None else f"{key}>:after"
        rows = db.execute(f"""SELECT {key} AS run_id,{scope} AS scope,{owner} AS owner
            FROM {table} WHERE {owned} AND {kind}='standalone' AND {owner}<>''
                AND {selection} ORDER BY {key} LIMIT :limit""",
            {"run": run_id, "after": after, "limit": limit}).fetchall()
        return [{"run_id": row["run_id"], "scope": json.loads(row["scope"]), "owner": row["owner"]} for row in rows]

    def recover(self, *, stop=None, retry_delay=30.0):
        """Walk once; a background caller retains a failed page until delivery.

        No database connection is held across HTTP or a retry wait. Shutdown
        interrupts that wait and prevents the next page, after any in-flight
        request reaches the gateway's ordinary timeout/response boundary.
        """
        counts = {"registered": 0, "missing": 0}
        for domain, tables in SOURCES.items():
            for table, key, spec, owned in tables:
                after, page, failed = "", None, False
                while stop is None or not stop.is_set():
                    try:
                        if page is None:
                            if not self.app.has_domain(domain):
                                break
                            with closing(connect(self.app.db_target(domain))) as db, db.session():
                                if not sa.inspect(db.connection).has_table(table):
                                    break
                                page = self._select(db, table, key, spec, owned,
                                                    after=after, limit=self.page_size)
                            if not page:
                                break
                        result = self.gateway.register_research_bindings(page)
                    except Exception:
                        if stop is None:
                            raise
                        if not failed:
                            LOG.exception("Auxiliary Run directory recovery deferred for %s/%s", domain, table)
                        failed = True
                        if stop.wait(retry_delay):
                            return counts
                        continue
                    for field in counts:
                        counts[field] += len(result[field])
                    after, finished = page[-1]["run_id"], len(page) < self.page_size
                    page, failed = None, False
                    if finished:
                        break
                if stop is not None and stop.is_set():
                    return counts
        return counts

    def register_created(self, run_id):
        """A reserved/missing Run is indexed only after its exact create succeeds."""
        binding = None
        for domain, tables in SOURCES.items():
            if not self.app.has_domain(domain):
                continue
            with closing(connect(self.app.db_target(domain))) as db, db.session():
                inspector = sa.inspect(db.connection)
                for table, key, spec, owned in tables:
                    if not inspector.has_table(table):
                        continue
                    rows = self._select(db, table, key, spec, owned, run_id=run_id, limit=1)
                    if rows:
                        if binding is not None and binding != rows[0]:
                            raise ValueError("Persisted auxiliary Run owners disagree")
                        binding = rows[0]
        if binding is not None:
            return self.gateway.register_research_bindings([binding])
        return {"registered": [], "missing": []}
