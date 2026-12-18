"""Derive waiting Main dependencies from the existing task and Run owners."""
from dataclasses import dataclass, field
import json

from ..storage.sql import json_text
from ._storage import identity, normalize_scope
from .work import _prune_positions, _records, _scope_page, _sequence_cut
from .work_sources import sources
from .request_tool import delegated_call


@dataclass
class KnowledgeDemand:
    items: set = field(default_factory=set)
    scopes: dict = field(default_factory=dict)
    acquisitions: list = field(default_factory=list)


def _waiting(state):
    return (state["status"] == "waiting" and state.get("waiting_reason") == "external_tools"
            and state.get("domain_status") not in {"paused", "cancelled"})


class DemandDiscovery:
    """Observation positions only; every returned dependency is read afresh."""

    def __init__(self, capacity):
        self.capacity = max(1, capacity)
        self.session_after = ""
        self.session_through = None
        self.run_after = {}
        self.call_after = {}
        self.task_after = {}
        self.paths = {}
        self.branch_after = {}
        self.native = None

    def _mains(self, research):
        db = research.db
        table = "research_runs r JOIN research_sessions s ON s.id=r.session_id"
        pending = ("r.consumed=0 AND r.status='waiting' AND r.kind IN ('core','dialogue','spirit') "
                   "AND s.paused=0 AND s.cancelled=0")
        _prune_positions(db, self.run_after, table, "r.session_id", pending, self.capacity)
        for positions in (self.call_after, self.task_after, self.paths, self.branch_after):
            _prune_positions(db, positions, table, "r.id",
                "r.consumed=0 AND r.status='waiting' AND s.paused=0 AND s.cancelled=0", self.capacity)
        sessions, self.session_through = _scope_page(db, table, "r.session_id", pending,
            self.session_after, self.session_through, self.capacity, sequence=("research_runs", "r.rowid"))
        if not sessions:
            self.session_after, self.session_through = "", None
            self.run_after.clear()
            return []
        self.session_after = sessions[-1]
        fields = ",".join(f"{json_text(db.dialect, 'r.control_data', 'spec', *path)} AS {name}" for name, path in (
            ("scope_json", ("scope",)), ("loop_id", ("domain", "loop_id"))))
        reason = json_text(db.dialect, "r.control_data", "snapshot", "waiting_reason")
        query = f"""SELECT r.id AS run_id,r.session_id,{fields} FROM {table}
            WHERE {pending} AND {reason}='external_tools' AND r.session_id=:session
              AND r.rowid<=:cutoff AND r.id>:after AND r.id<=:through ORDER BY r.id LIMIT 1"""

        def last(session):
            cutoff = _sequence_cut(db, ("research_runs", "r.rowid"))
            row = db.execute(f"SELECT r.id FROM {table} WHERE {pending} AND r.session_id=:session "
                             "ORDER BY r.id DESC LIMIT 1", {"session": session}).fetchone()
            return (row[0] if row else ""), cutoff

        result = []
        for session in sessions:
            after, boundary = self.run_after.get(session, ("", None))
            through, cutoff = last(session) if boundary is None else boundary
            values = {"session": session, "after": after, "through": through, "cutoff": cutoff}
            row = db.execute(query, values).fetchone()
            if row is None and after:
                through, cutoff = last(session)
                row = db.execute(query, {**values, "after": "", "through": through, "cutoff": cutoff}).fetchone()
            if row is None:
                self.run_after.pop(session, None)
                continue
            self.run_after[session] = (row["run_id"], (through, cutoff))
            result.append(dict(row))
        return result

    def _pending_calls(self, gateway, run_id):
        calls = gateway.pending_tools(run_id)
        actions = {"wait", "investigate", "interpret", "overview", "synthesize", "search", "gap_search", "acquire"}
        selected = []
        for call in calls:
            if not isinstance(call.get("arguments"), dict):
                continue
            if call["name"] == "session":
                condition = call["arguments"].get("condition")
                if (call["arguments"].get("action") == "wait_for" and isinstance(condition, dict)
                        and condition.get("task_ids")):
                    selected.append(call)
                continue
            if call["name"] != "knowledge":
                continue
            if "request" in call["arguments"]:
                try:
                    call = delegated_call(call)
                except ValueError:
                    continue
            if call["arguments"].get("action") in actions and not call["arguments"].get("background"):
                selected.append(call)
        calls = sorted(selected, key=lambda call: call["tool_call_id"])
        ids = {call["tool_call_id"] for call in calls}
        for positions in (self.task_after, self.paths, self.branch_after):
            if run_id in positions:
                positions[run_id] = {key: value for key, value in positions[run_id].items() if key in ids}
        return calls

    def _calls(self, calls, run_id, limit):
        # A single Turn can request many tools. Rotate that finite pending set.
        after = self.call_after.get(run_id, "")
        later = [call for call in calls if call["tool_call_id"] > after]
        page = (later or calls)[:limit]
        if page:
            self.call_after[run_id] = page[-1]["tool_call_id"]
        return page

    @staticmethod
    def _record(knowledge, source, cursor):
        query = source.project(source.select(where=f" AND {source.cursor}=:cursor"))
        rows = knowledge.db.execute(query, {"cursor": cursor})
        return next(_records(knowledge, source, rows), None)

    def _logical(self, knowledge, task_id, caller, definitions):
        db = knowledge.db
        scope = json.loads(caller["scope_json"])
        loop = json_text(db.dialect, "n.spec_json", "domain", "loop_id")
        row = db.execute(f"""SELECT t.scope_json,t.session_id,n.run_id,n.acknowledged,{loop} AS loop_id
            FROM knowledge_agent_tasks t JOIN knowledge_tasks n ON n.task_id=t.current_task_id
            WHERE t.task_id=:task""", {"task": task_id}).fetchone()
        if (row is None or row["session_id"] != caller["session_id"] or row["loop_id"] != caller["loop_id"]
                or any(json.loads(row["scope_json"]).get(name) != scope.get(name)
                       for name in ("user_id", "workspace_id"))):
            return None, []
        record = self._record(knowledge, definitions["logical"], task_id)
        return record, [dict(row)] if record and row["acknowledged"] else []

    def _wait_task(self, research, caller, call, retained_run):
        saved = research.store.one("""SELECT condition FROM research_waits
            WHERE run_id=:run AND tool_call_id=:call AND session_id=:session AND status='waiting'""",
            {"run": caller["run_id"], "call": call["tool_call_id"], "session": caller["session_id"]})
        if saved is None:
            return None
        condition = json.loads(saved["condition"])
        if condition != call["arguments"].get("condition"):
            return None
        tasks = sorted(set(condition.get("task_ids", [])))
        if not tasks:
            return None
        positions = self.task_after.setdefault(caller["run_id"], {})
        after = positions.get(call["tool_call_id"], "")
        task = after if retained_run and after in tasks else next((task for task in tasks if task > after), tasks[0])
        positions[call["tool_call_id"]] = task
        works = research.store.all("""SELECT kind,task_id,loop_id FROM research_support_work
            WHERE session_id=:session AND task_id=:task""", {"session": caller["session_id"], "task": task})
        return works[0] if len(works) == 1 and works[0]["kind"] == "knowledge" else None

    def _operation(self, knowledge, kind, operation, caller, definitions, limit, tool_call_id, retained_run):
        db = knowledge.db
        scope = normalize_scope(json.loads(caller["scope_json"]))
        cursor = identity([scope, operation])
        record = self._record(knowledge, definitions[kind], cursor)
        if not record:
            return None, []
        rows = []
        if kind == "overview":
            spec, prefix = "n.spec_json", ()
            query = """FROM knowledge_overview_stages s JOIN knowledge_tasks n ON n.task_id=s.run_task_id
                WHERE s.task_key=:key AND s.output_json IS NULL AND s.error_json IS NULL AND n.acknowledged=1"""
            run = "n.run_id"
        elif kind == "synthesis":
            spec, prefix = "r.control_data", ("spec",)
            query = """FROM knowledge_synthesis_stages s JOIN auxiliary_runs r ON r.run_id=s.run_id
                WHERE s.task_key=:key AND s.output_ref_json IS NULL AND s.error_json IS NULL AND r.snapshot IS NOT NULL"""
            run = "s.run_id"
        else:
            return record, rows
        fields = ",".join(f"{json_text(db.dialect, spec, *prefix, *path)} AS {name}" for name, path in (
            ("scope_json", ("scope",)), ("session_id", ("domain", "session_id")),
            ("loop_id", ("domain", "loop_id"))))
        def page(where="", values=None):
            return [dict(row) for row in db.execute(
                f"SELECT {run} AS run_id,{fields} {query}{where} ORDER BY s.level,s.position LIMIT :limit",
                {"key": cursor, "limit": limit, **(values or {})})]

        if retained_run is not None:
            rows = page(f" AND {run}=:retained", {"retained": retained_run})
            if rows:
                return record, rows
        branches = self.branch_after.setdefault(caller["run_id"], {})
        after = branches.get(tool_call_id)
        position = db.execute(f"SELECT s.level,s.position {query} AND {run}=:after LIMIT 1",
                              {"key": cursor, "after": after}).fetchone() if after else None
        if position is not None:
            rows = page(" AND (s.level,s.position)>(:level,:position)", dict(position))
        if not rows:
            rows = page()
        if rows:
            branches[tool_call_id] = rows[-1]["run_id"]
        return record, rows

    def _target(self, research, knowledge, caller, call, definitions, limit, retained_run):
        args = call["arguments"]
        action = args.get("action")
        if call["name"] == "session":
            work = self._wait_task(research, caller, call, retained_run)
            if work:
                return self._logical(knowledge, work["task_id"], {**caller, "loop_id": work["loop_id"]}, definitions), None
            return (None, []), None
        operation = caller["run_id"] + ":" + call["tool_call_id"]
        if action in {"investigate", "interpret"} and not args.get("background"):
            return self._logical(knowledge, operation, caller, definitions), None
        if action == "wait" and isinstance(args.get("task_id"), str):
            return self._logical(knowledge, args["task_id"], caller, definitions), None
        kind = {"overview": "overview", "synthesize": "synthesis", "search": "search", "gap_search": "search"}.get(action)
        if kind:
            return self._operation(knowledge, kind, operation, caller, definitions, limit,
                                   call["tool_call_id"], retained_run), None
        if action == "acquire":
            scope = normalize_scope(json.loads(caller["scope_json"]))
            exists = knowledge.db.execute("""SELECT 1 FROM knowledge_acquisitions
                WHERE key=:key AND (result_json IS NULL OR interpretation_ready=0)""",
                {"key": identity([scope, operation])}).fetchone()
            if exists:
                return (None, []), (operation, scope)
        return (None, []), None

    def _walk(self, research, knowledge, gateway, root, root_call, definitions, allowance):
        caller, call = root, root_call
        saved = self.paths.setdefault(root["run_id"], {})
        previous = saved.get(root_call["tool_call_id"], [])
        prefix, seen, items, acquisitions, run_ids = [], set(), {}, [], set()
        calls_by_run = {}

        def pending(run_id):
            if run_id not in calls_by_run:
                calls_by_run[run_id] = self._pending_calls(gateway, run_id)
            return calls_by_run[run_id]

        while (caller["run_id"], call["tool_call_id"]) not in seen:
            current = caller["run_id"], call["tool_call_id"]
            seen.add(current)
            retained_run = previous[len(prefix)][0] if len(prefix) < len(previous) else None
            (record, children), acquisition = self._target(research, knowledge, caller, call, definitions,
                                                         max(1, allowance), retained_run)
            states = [(child, gateway.state(child["run_id"])) for child in children]
            stopped = states and all(state["status"] == "paused" or state.get("domain_status") == "paused"
                                     for _, state in states)
            if record and not stopped:
                key, scope, _ = record
                items[key] = scope
            if acquisition and acquisition not in acquisitions:
                acquisitions.append(acquisition)
            waiting = []
            for child, state in states:
                if (state["status"] in {"paused", "cancelled", "completed", "failed"}
                        or state.get("domain_status") in {"paused", "cancelled"}):
                    continue
                run_ids.add(child["run_id"])
                if _waiting(state):
                    waiting.append(child)

            # Recheck the actual current bindings and pending calls of the saved
            # path. A successor or completed ancestor cannot lend its old demand.
            if len(prefix) < len(previous):
                run, tool = previous[len(prefix)]
                child = next((item for item in waiting if item["run_id"] == run), None)
                next_call = next((item for item in pending(run) if item["tool_call_id"] == tool), None) if child else None
                if next_call:
                    prefix.append((run, tool))
                    caller, call = child, next_call
                    continue
                previous = prefix

            allowance -= 1
            branches = self.branch_after.setdefault(caller["run_id"], {})
            after = branches.get(call["tool_call_id"], "")
            waiting.sort(key=lambda child: child["run_id"])
            waiting = [child for child in waiting if child["run_id"] > after] + [
                child for child in waiting if child["run_id"] <= after]
            selected = None
            for child in waiting:
                choices = self._calls(pending(child["run_id"]), child["run_id"], 1)
                if choices and (child["run_id"], choices[0]["tool_call_id"]) not in seen:
                    branches[call["tool_call_id"]] = child["run_id"]
                    selected = child, choices[0]
                    break
            if selected is None:
                prefix = []
                break
            caller, call = selected
            prefix.append((caller["run_id"], call["tool_call_id"]))
            if allowance <= 0:
                break
        # This is a traversal position, not a pending-work queue. The next tick
        # rechecks every ancestor; even one Worker slot can reach a nested wait.
        saved[root_call["tool_call_id"]] = prefix
        return items, acquisitions, run_ids

    def pending(self, research, knowledge, gateway):
        result = KnowledgeDemand()
        if not callable(getattr(gateway, "pending_tools", None)):
            return result
        roots = self._mains(research)
        if roots and self.native is None:
            method = getattr(gateway, "model_dependencies", None)
            self.native = bool(callable(method) and gateway.capabilities().get("model_dependencies", False))
        definitions = {source.name: source for source in sources(knowledge.db.dialect)}
        allowance = max(1, self.capacity // max(1, len(roots)))
        for root in roots:
            root_id = root["run_id"]
            if not _waiting(gateway.state(root_id)):
                continue
            for root_call in self._calls(self._pending_calls(gateway, root_id), root_id, 1):
                items, acquisitions, run_ids = self._walk(research, knowledge, gateway, root, root_call, definitions, allowance)
                if self.native and not gateway.model_dependencies(root_id, root_call["tool_call_id"], sorted(run_ids))["active"]:
                    continue
                result.items.update(items)
                result.scopes.update(items)
                result.acquisitions.extend(item for item in acquisitions if item not in result.acquisitions)
        return result
