"""Session-owned support work, excluding shared Knowledge and Dreaming assets.

The lifecycle owner must block admission before planning/cancelling, persist the
returned plan, and complete Native purge before cleanup. Native is the authority
for terminal Runs and executions; a missing Run or a stale local snapshot is not
proof. No function here refunds budgets, removes files, or writes Research state.
"""
from contextlib import ExitStack, closing, contextmanager
from copy import deepcopy
import json

from .database import connect
from .storage.config import local_path
from .storage.locks import operation_lock
from .storage.sql import json_text
from .ttcs._runs import Conflict, NotReady, RunBindings, TERMINAL, digest, encode


# Dependency order and exact ownership columns, never caller-provided SQL names.
_TABLES = {
    "ttcs": {
        **{name: "task_id" for name in ("ttcs_collections", "ttcs_integrations", "ttcs_controls",
            "ttcs_inputs", "ttcs_material_sources", "ttcs_work_units", "ttcs_material_plans", "ttcs_tasks")},
    },
    "long_memory": {
        **{name: "job_id" for name in ("long_memory_retries", "long_memory_batches", "long_memory_inputs", "long_memory_jobs")},
        "long_memory_raw": "version_id",
        **{name: "session_id" for name in ("long_memory_sources", "long_memory_revisions", "long_memory_files", "long_memory_sessions")},
    },
    "knowledge": {
        "knowledge_task_events": "task_id", "knowledge_agent_tasks": "task_id",
        "knowledge_overview_stages": "task_key", "knowledge_synthesis_stages": "task_key",
        "knowledge_overviews": "key", "knowledge_syntheses": "key", "knowledge_tasks": "task_id",
        "knowledge_activity": "key", "knowledge_session_sources": "key", "knowledge_session_source_runs": "key",
    },
    "continuation": {"continuation_jobs": "job_id"},
}


def _json(value):
    return json.loads(value) if isinstance(value, str) else value


def _sessions(sessions):
    result = {}
    for session in sessions:
        value = {"id": session["id"], "scope": deepcopy(_json(session["scope"]))}
        if not value["id"] or any(not value["scope"].get(key) for key in ("user_id", "workspace_id")):
            raise ValueError("Purge needs frozen Session IDs and owner/workspace scopes")
        if value["id"] in result and result[value["id"]] != value:
            raise Conflict("Conflicting Session owner in purge plan")
        result[value["id"]] = value
    return result


def _owned(sessions, session_id, scope):
    session = sessions.get(session_id)
    return bool(session and all(scope.get(key) == session["scope"].get(key)
                               for key in ("user_id", "workspace_id")))


def _in(column, values, prefix="id"):
    params = {prefix + str(index): value for index, value in enumerate(sorted(set(values)))}
    return (f"{column} IN ({','.join(':' + key for key in params)})" if params else "1=0", params)


class _Domain:
    """Current owner schema, with every enumeration scoped in SQL."""
    def __init__(self, db, sessions):
        self.db, self.sessions = db, sessions

    def json(self, column, *path):
        return json_text(self.db.dialect, column, *path)

    def ownership(self, session_column, scope_column):
        clauses, params, groups = [], {}, {}
        for sid, session in self.sessions.items():
            scope = session["scope"]
            groups.setdefault((scope["user_id"], scope["workspace_id"]), []).append(sid)
        for index, ((user, workspace), ids) in enumerate(groups.items()):
            prefix = "s" + str(index)
            condition, values = _in(session_column, ids, prefix + "id")
            clauses.append(f"({condition} AND {self.json(scope_column, 'user_id')}=:{prefix}user"
                           f" AND {self.json(scope_column, 'workspace_id')}=:{prefix}workspace)")
            params.update(values, **{prefix + "user": user, prefix + "workspace": workspace})
        return " OR ".join(clauses) or "1=0", params

    def rows(self, table, columns, condition):
        where, params = condition
        return self.db.execute(f"SELECT {columns} FROM {table} WHERE {where}", params).fetchall()

    def owned(self, table, columns, session_column, scope_column):
        return self.rows(table, columns, self.ownership(session_column, scope_column))

    def ids(self, table, columns, column, values):
        return self.rows(table, columns, _in(column, values)) if values else []


def _discover(application, sessions, seeds=None, *, only=None):
    sessions = _sessions(sessions)
    result = {"version": 1, "sessions": list(sessions.values()), "runs": [], "domains": {}}
    runs = {}

    def run(spec, session_id=None):
        spec = _json(spec)
        sid = spec.get("domain", {}).get("session_id", session_id)
        if not _owned(sessions, sid, spec["scope"]):
            raise Conflict("Support Run has a different Session owner")
        item = {"run_id": spec["run_id"], "scope": deepcopy(spec["scope"]), "session_id": sid}
        if item["run_id"] in runs and runs[item["run_id"]] != item:
            raise Conflict("Conflicting saved scopes for support Run " + item["run_id"])
        runs[item["run_id"]] = item

    for item in seeds or ():
        run({"run_id": item["run_id"], "scope": item["scope"], "domain": {"session_id": item["session_id"]}})
    if seeds is None and application.has_domain("research"):
        with closing(connect(application.db_target("research"))) as db:
            view = _Domain(db, sessions)
            for row in view.owned("research_runs", "session_id,spec", "session_id", view.json("control_data", "spec", "scope")):
                spec = _json(row["spec"])
                if _owned(sessions, row["session_id"], spec["scope"]):
                    run(spec, row["session_id"])

    for domain in _TABLES:
        if only is not None and domain != only:
            continue
        if not application.has_domain(domain):
            continue
        data = {"objects": {}, "tasks": [], "bindings": []}
        result["domains"][domain] = data
        with closing(connect(application.db_target(domain))) as db:
            view = _Domain(db, sessions)
            owners = {}

            def select(table, values):
                if values:
                    data["objects"][table] = sorted(set(values))

            def task(kind, identifier, sid, scope, **extra):
                data["tasks"].append({"kind": kind, "id": identifier, "session_id": sid,
                                      "scope": deepcopy(scope), **extra})

            if domain == "ttcs":
                ids = []
                for row in view.owned("ttcs_tasks", "task_id,request", view.json("request", "parent", "session_id"),
                                      view.json("request", "scope")):
                    request = _json(row["request"])
                    sid = request.get("parent", {}).get("session_id")
                    if _owned(sessions, sid, request["scope"]):
                        ids.append(row["task_id"])
                        owners["ttcs:" + row["task_id"]] = sid
                        task("ttcs", row["task_id"], sid, request["scope"])
                for table in _TABLES[domain]:
                    select(table, ids)
            elif domain == "long_memory":
                selected = {}
                for row in view.owned("long_memory_sessions", "session_id,scope", "session_id", "scope"):
                    scope = _json(row["scope"])
                    if _owned(sessions, row["session_id"], scope):
                        selected[row["session_id"]] = scope
                        task("memory_session", row["session_id"], row["session_id"], scope)
                jobs = []
                for row in view.ids("long_memory_jobs", "job_id,session_id", "session_id", selected):
                    if row["session_id"] in selected:
                        jobs.append(row["job_id"])
                        owners["long-memory:" + row["job_id"]] = row["session_id"]
                        task("memory_job", row["job_id"], row["session_id"], selected[row["session_id"]])
                for table, column in _TABLES[domain].items():
                    if column == "job_id":
                        select(table, jobs)
                    elif column == "session_id":
                        select(table, selected)
                select("long_memory_raw", [row["version_id"] for row in view.ids(
                    "long_memory_raw", "version_id", "session_id", selected)])
            elif domain == "knowledge":
                from .knowledge.tasks import KnowledgeTasks
                native = {}
                for row in view.owned("knowledge_tasks", "task_id,run_id,spec_json", view.json("spec_json", "domain", "session_id"),
                                      view.json("spec_json", "scope")):
                    spec = _json(row["spec_json"])
                    sid = spec["domain"].get("session_id")
                    if _owned(sessions, sid, spec["scope"]):
                        if spec["run_id"] != row["run_id"]:
                            raise Conflict("Knowledge task differs from its native Run")
                        native[row["task_id"]] = spec
                        owners[KnowledgeTasks._owner(row["task_id"])] = sid
                        run(spec)
                        task("knowledge_native", row["task_id"], sid, spec["scope"])
                logical = []
                where, values = view.ownership("session_id", "scope_json")
                linked, linked_values = _in("current_task_id", native, "native")
                for row in view.rows("knowledge_agent_tasks", "task_id,scope_json,session_id,current_task_id",
                                     (f"({where}) OR ({linked})", {**values, **linked_values})):
                    scope = _json(row["scope_json"])
                    owned = _owned(sessions, row["session_id"], scope)
                    if owned != (row["current_task_id"] in native):
                        raise Conflict("Knowledge logical/native task ownership differs")
                    if owned:
                        logical.append(row["task_id"])
                        task("knowledge_logical", row["task_id"], row["session_id"], scope,
                             current_task_id=row["current_task_id"])
                select("knowledge_tasks", native)
                select("knowledge_agent_tasks", logical)
                select("knowledge_task_events", logical)
                for table, stage in (("knowledge_overviews", "knowledge_overview_stages"),
                                     ("knowledge_syntheses", "knowledge_synthesis_stages")):
                    keys = []
                    for row in view.owned(table, "key,scope_json,operation_id,request_json",
                                          view.json("request_json", "spec", "domain", "session_id"),
                                          view.json("request_json", "spec", "scope")):
                        request = _json(row["request_json"])
                        spec = request["spec"]
                        sid = spec["domain"].get("session_id")
                        if _owned(sessions, sid, spec["scope"]):
                            keys.append(row["key"])
                            task(table, row["key"], sid, _json(row["scope_json"]), operation_id=row["operation_id"])
                    select(table, keys)
                    select(stage, keys)
                    if table == "knowledge_overviews":
                        for row in view.ids(stage, "spec_json", "task_key", keys):
                            if row["spec_json"]:
                                run(row["spec_json"])
                select("knowledge_activity", [row["key"] for row in view.owned(
                    "knowledge_activity", "key", "session_id", "scope_json")])
            else:
                for row in view.owned("continuation_jobs", "job_id,run_id,record",
                                      view.json("record", "snapshot", "spec", "domain", "session_id"),
                                      view.json("record", "snapshot", "spec", "scope")):
                    record = _json(row["record"])
                    spec = record.get("snapshot", {}).get("spec")
                    if spec and _owned(sessions, spec["domain"].get("session_id"), spec["scope"]):
                        run(spec)
                        sid = spec["domain"]["session_id"]
                        owners["continuation:" + record.get("organizer_job_id", row["job_id"])] = sid
                        task("continuation", row["job_id"], sid, spec["scope"], source_run_id=row["run_id"])
                select("continuation_jobs", [item["id"] for item in data["tasks"]])

            where, values = view.ownership(view.json("control_data", "spec", "domain", "session_id"), view.json("control_data", "spec", "scope"))
            linked, linked_values = _in("owner", owners, "owner")
            for row in view.rows("auxiliary_runs", "owner,branch_id,run_id,spec",
                                 (f"({where}) OR ({linked})", {**values, **linked_values})):
                spec = _json(row["spec"])
                sid = spec.get("domain", {}).get("session_id", owners.get(row["owner"]))
                if row["owner"] not in owners and not _owned(sessions, sid, spec["scope"]):
                    continue
                if row["owner"] in owners and sid != owners[row["owner"]]:
                    raise Conflict("Auxiliary binding belongs to another Session")
                if spec["run_id"] != row["run_id"]:
                    raise Conflict("Auxiliary binding differs from its native Run")
                run(spec, sid)
                data["bindings"].append({"owner": row["owner"], "branch_id": row["branch_id"], "run_id": row["run_id"]})
            data["tasks"].sort(key=lambda item: (item["kind"], item["id"]))
            data["bindings"].sort(key=lambda item: (item["owner"], item["branch_id"]))
            bindings = {(item["owner"], item["branch_id"]) for item in data["bindings"]}
            data["trace_export_ids"] = sorted(row["command_id"] for row in view.ids("auxiliary_commands",
                "command_id,owner,branch_id,operation", "owner", {owner for owner, _ in bindings})
                if row["operation"] == "trace_export" and (row["owner"], row["branch_id"]) in bindings)
    if "knowledge" in result["domains"]:
        from .knowledge.session_sources import _key
        keys = {_key(item["scope"], item["session_id"], item["run_id"]) for item in runs.values()}
        with closing(connect(application.db_target("knowledge"))) as db:
            view = _Domain(db, sessions)
            objects = result["domains"]["knowledge"]["objects"]
            found = sorted(row["key"] for row in view.ids("knowledge_session_source_runs", "key", "key", keys))
            if found:
                objects["knowledge_session_source_runs"] = found
            # A source Run is provenance, not necessarily the binding owner.
            # Reconstruct the complete hash to avoid removing inherited access.
            found = []
            source_run = view.json("source_json", "run_id")
            for row in view.ids("knowledge_session_sources", f"key,ref_json,{source_run} AS run_id", source_run, runs):
                item = runs[row["run_id"]]
                if row["key"] == _key(item["scope"], item["session_id"], _json(row["ref_json"])):
                    found.append(row["key"])
            if found:
                objects["knowledge_session_sources"] = sorted(set(found))
    result["runs"] = sorted(runs.values(), key=lambda item: item["run_id"])
    return result


def plan(application, sessions, *, seed_runs=None):
    """Read-only, JSON-serializable deletion plan; retain original Run scopes.

    sessions is an iterable of frozen {id, scope} records. A project move does
    not change user/workspace ownership. Source references are not ownership:
    Dreaming, Universe, material caches/publications/files and Skills stay intact.
    seed_runs is the records owner's [{run_id, scope, session_id}] list; supplying
    it (including []) skips Research enumeration. Hash-only legacy source-access
    bindings without a known source Run remain: there is no indexed Session
    ownership column, and purging one Session must not enumerate all materials.
    """
    return _discover(application, sessions, seed_runs)


def _current(application, saved, *, only=None):
    if saved.get("version") != 1:
        raise ValueError("Unsupported support purge plan")
    current = _discover(application, saved["sessions"], saved["runs"], only=only)
    for domain, data in current["domains"].items():
        old = saved["domains"].get(domain, {})
        for name in ("tasks", "bindings"):
            if not {encode(item) for item in data[name]} <= {encode(item) for item in old.get(name, [])}:
                raise NotReady("Support work changed; refresh and cancel the purge plan: " + domain)
        for table, ids in data["objects"].items():
            if not set(ids) <= set(old.get("objects", {}).get(table, [])):
                raise NotReady("Support work changed; refresh the purge plan: " + table)
    if current["runs"] != saved["runs"]:
        raise NotReady("Support Runs changed; repeat Native purge with a fresh plan")
    return current


@contextmanager
def _command_lock(application, domain, owner):
    target = application.db_target(domain)
    path = local_path(target).with_suffix(".auxiliary-commands") / digest(owner)
    with operation_lock(target, path, "auxiliary-commands", owner) as check:
        yield check


def _stop_pipelines(knowledge, tasks):
    for item in tasks:
        if item["kind"] not in {"knowledge_overviews", "knowledge_syntheses"}:
            continue
        overview = item["kind"] == "knowledge_overviews"
        owner = knowledge._overviews() if overview else knowledge._syntheses()
        row = owner._row(item["operation_id"], item["scope"])
        key = owner._keys(_json(row["request_json"]), item["scope"])[2] if overview else item["id"]
        kind = "knowledge-overview" if overview else "knowledge-synthesis"
        with operation_lock(knowledge.state_path, owner.root / (key + ".lock"), kind, key) as check:
            row = owner._row(item["operation_id"], item["scope"])
            check()
            if row["status"] in {"pending", "running", "waiting", "paused", "partial"}:
                if overview:
                    owner._update(item["id"], status="cancelled")
                else:
                    owner._update(item["id"], "cancelled", row["phase"])


def cancel(application, saved, command_id):
    """Stop logical owners, then return a refreshed plan for Native purge.

    The caller keeps Session admission closed across retries. Existing owner
    locks and command IDs serialize against dispatch; no new purge state store
    or global lock is introduced. Errors leave the lifecycle purge pending.
    """
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("Purge cancellation needs a command_id")
    if saved.get("version") != 1:
        raise ValueError("Unsupported support purge plan")
    # A lost cancel response may already have adopted a legacy logical task.
    # Re-enumerate under the lifecycle admission gate instead of rejecting it.
    current = _discover(application, saved["sessions"], saved["runs"])
    for domain, data in current["domains"].items():
        target = application.db_target(domain)
        def identity(item):
            return "purge-support:" + digest([command_id, domain, item["id"]])
        if domain == "ttcs" and data["tasks"]:
            from .ttcs import TTCSService
            owner = TTCSService(target, application.gateway)
            for item in data["tasks"]:
                owner.control(item["id"], "cancel", identity(item))
        elif domain == "long_memory" and data["tasks"]:
            from .long_memory import LongMemoryService
            owner = LongMemoryService(target, application.gateway, None)
            for item in data["tasks"]:
                if item["kind"] == "memory_session":
                    state = owner._session(item["id"])
                    if state["enabled"]:
                        owner.configure(item["id"], scope=state["scope"], goal=state["goal"],
                            expected_revision=state["revision"], enabled=False, **state["config"])
                elif owner._job(item["id"])["status"] not in {"published", "cancelled", "failed"}:
                    owner.control(item["id"], "cancel", identity(item))
        elif domain == "knowledge" and data["tasks"]:
            from .knowledge import KnowledgeService
            from .support_api import SupportAPI
            with closing(KnowledgeService(SupportAPI(application).universe(), state_path=target,
                                         gateway=application.gateway)) as owner:
                _stop_pipelines(owner, data["tasks"])
                logical = [item for item in data["tasks"] if item["kind"] == "knowledge_logical"]
                linked = {item["current_task_id"] for item in logical} | {item["id"] for item in logical}
                selected = logical + [item for item in data["tasks"]
                    if item["kind"] == "knowledge_native" and item["id"] not in linked]
                for item in selected:
                    owner.cancel(item["id"], scope=item["scope"], session_id=item["session_id"], command_id=identity(item))
        # Include synthesis/continuation and legacy bindings without a logical task.
        # Cancellation supersedes a reserved create under the owner's existing lock.
        refreshed = _discover(application, saved["sessions"], current["runs"], only=domain)["domains"].get(domain, data)
        bindings = RunBindings(target, application.gateway)
        for item in refreshed["bindings"]:
            row = next(row for row in bindings.rows(item["owner"]) if row["branch_id"] == item["branch_id"])
            snapshot, observations = _json(row["snapshot"]), _json(row["observations"])
            if (snapshot and snapshot["status"] in TERMINAL) or observations.get("cancelled_before_create"):
                continue
            if domain == "knowledge":
                with closing(connect(target)) as db:
                    cancelled = db.execute("SELECT cancellation_json FROM knowledge_tasks WHERE run_id=:run",
                                           {"run": item["run_id"]}).fetchone()
                    if cancelled and cancelled[0]:
                        continue
            bindings.command(item["owner"], "cancel", {},
                             "purge-support:" + digest([command_id, domain, item["owner"]]), item["branch_id"])
        if domain == "continuation" and data["tasks"]:
            from .continuation import ContinuationService
            owner = ContinuationService(target, application.gateway, None)
            for item in data["tasks"]:
                owner.retire(item["id"], "Owning Session is being purged")
    return _discover(application, saved["sessions"], saved["runs"])


def _delete_raw(db, ids):
    for version in ids:
        row = db.execute("SELECT rowid,record FROM long_memory_raw WHERE version_id=:version",
                         {"version": version}).fetchone()
        if row is None:
            continue
        if db.dialect == "postgresql":
            db.execute("DELETE FROM long_memory_search WHERE version_id=:version", {"version": version})
        else:
            for table in ("long_memory_search", "long_memory_substrings"):
                db.execute(f"INSERT INTO {table}({table},rowid,version_id,text) VALUES('delete',:rowid,:version,:text)",
                           {"rowid": row["rowid"], "version": version, "text": row["record"]})


def _owner_locks(application, domain, data, stack):
    """Match producer lock identities and order before taking command locks."""
    target = application.db_target(domain)
    path = local_path(target)
    checks, locks = [], set()
    if domain == "knowledge":
        from .knowledge._storage import identity
        from .knowledge.overview import OverviewService
        with closing(connect(target)) as db:
            for item in data["tasks"]:
                if item["kind"] in {"knowledge_overviews", "knowledge_syntheses"}:
                    table = item["kind"]
                    row = db.execute(f"SELECT request_json FROM {table} WHERE key=:key", {"key": item["id"]}).fetchone()
                    if row is None:
                        continue
                    overview = table == "knowledge_overviews"
                    key = OverviewService._keys(_json(row[0]), item["scope"])[2] if overview else item["id"]
                    kind = "knowledge-overview" if overview else "knowledge-synthesis"
                    directory = "knowledge-overviews" if overview else "knowledge-syntheses"
                    locks.add((0, kind, key, path.parent / directory / (key + ".lock")))
                elif item["kind"] == "knowledge_native":
                    locks.add((1, "knowledge-submission", item["id"],
                               path.with_name(path.name + ".submissions") / (identity(item["id"]) + ".lock")))
    for _, kind, key, lock_path in sorted(locks):
        checks.append(stack.enter_context(operation_lock(target, lock_path, kind, key)))
    for owner in sorted({item["owner"] for item in data["bindings"]}):
        checks.append(stack.enter_context(_command_lock(application, domain, owner)))
    return checks


def _assert_stopped(db, domain, data):
    # These are owner stop receipts, not substitutes for Native purge completion.
    for item in data["bindings"]:
        row = db.execute("SELECT snapshot,observations FROM auxiliary_runs WHERE run_id=:run",
                         {"run": item["run_id"]}).fetchone()
        if row is None:
            continue
        snapshot, observations = _json(row["snapshot"]), _json(row["observations"])
        stopped = snapshot and snapshot["status"] in TERMINAL
        stopped = stopped or observations.get("cancelled_before_create", {}).get("run_id") == item["run_id"]
        stopped = stopped or db.execute("""SELECT 1 FROM auxiliary_commands WHERE owner=:owner
            AND branch_id=:branch AND operation='cancel' AND delivered=1""",
            {"owner": item["owner"], "branch": item["branch_id"]}).fetchone()
        if domain == "knowledge":
            row = db.execute("SELECT outcome_json,cancellation_json FROM knowledge_tasks WHERE run_id=:run",
                             {"run": item["run_id"]}).fetchone()
            if row:
                stopped = stopped or (_json(row[0]) or {}).get("status") in TERMINAL or bool(row[1])
        if not stopped:
            raise NotReady("Support dispatch is not stopped: " + item["run_id"])
    for item in data["tasks"]:
        kind, ident = item["kind"], item["id"]
        if kind == "ttcs":
            row = db.execute("SELECT 1 FROM ttcs_controls WHERE task_id=:id AND operation='cancel'", {"id": ident}).fetchone()
            stopped = bool(row)
        elif kind == "memory_session":
            row = db.execute("SELECT enabled FROM long_memory_sessions WHERE session_id=:id", {"id": ident}).fetchone()
            stopped = row is None or not row[0]
        elif kind == "memory_job":
            row = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:id", {"id": ident}).fetchone()
            stopped = row is None or row[0] in {"cancelled", "failed", "published"}
        elif kind in {"knowledge_overviews", "knowledge_syntheses"}:
            row = db.execute(f"SELECT status FROM {kind} WHERE key=:id", {"id": ident}).fetchone()
            stopped = row is None or row[0] in {"ready", "failed", "cancelled", "unavailable"}
        elif kind == "knowledge_native":
            row = db.execute("SELECT outcome_json,cancellation_json FROM knowledge_tasks WHERE task_id=:id", {"id": ident}).fetchone()
            stopped = row is None or (_json(row[0]) or {}).get("status") in TERMINAL or bool(row[1])
        elif kind == "continuation":
            row = db.execute("SELECT status FROM continuation_jobs WHERE job_id=:id", {"id": ident}).fetchone()
            stopped = row is None or row[0] in {"cancelled", "failed", "applied", "needs_capacity", "stale", "invalid_result"}
        else:
            continue
        if not stopped:
            raise NotReady("Support owner is not stopped: " + kind + ":" + ident)


def cleanup(application, saved):
    """Delete exact owned rows after the caller confirms completed Native purge.

    Hold admission closed until Research records/directories are also removed.
    Revalidate identity and refuse newly discovered work before deleting. Each
    domain transaction is atomic; replay after partial cross-domain cleanup is
    safe. Native completion is a caller precondition, not inferred from 404s.
    """
    current = _current(application, saved)
    for domain, data in current["domains"].items():
        with closing(connect(application.db_target(domain))) as db:
            _assert_stopped(db, domain, data)
    deleted = {}
    for domain, data in current["domains"].items():
        if not data["objects"] and not data["bindings"]:
            continue
        with ExitStack() as stack:
            checks = _owner_locks(application, domain, data, stack)
            data = _current(application, saved, only=domain)["domains"][domain]
            db = stack.enter_context(closing(connect(application.db_target(domain))))
            owners = []
            for item in data["tasks"]:
                kind = item["kind"]
                if kind == "ttcs":
                    owners.append(("ttcs", item["id"]))
                elif kind in {"memory_session", "memory_job"}:
                    owners.append(("long-memory-session", item["session_id"]))
                elif kind in {"knowledge_native", "knowledge_logical"}:
                    owners.append(("knowledge-task", item["id"]))
                elif kind == "continuation":
                    owners.append(("continuation", item["source_run_id"]))
            with db.transaction(write=True, owners=owners):
                for check in checks:
                    check()
                _assert_stopped(db, domain, data)
                count = 0
                for item in data["bindings"]:
                    for table in ("auxiliary_commands", "auxiliary_runs"):
                        count += db.execute(f"DELETE FROM {table} WHERE owner=:owner AND branch_id=:branch",
                                            {"owner": item["owner"], "branch": item["branch_id"]}).rowcount
                if domain == "long_memory":
                    _delete_raw(db, data["objects"].get("long_memory_raw", []))
                for table, column in _TABLES[domain].items():
                    for value in data["objects"].get(table, []):
                        count += db.execute(f"DELETE FROM {table} WHERE {column}=:value", {"value": value}).rowcount
                deleted[domain] = count
    return {"status": "completed", "deleted": deleted}
