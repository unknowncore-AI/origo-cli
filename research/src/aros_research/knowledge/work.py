"""Discover each pending Knowledge contribution through its advancing owner."""
import json
import threading
from itertools import islice

from ..storage.sql import json_text
from ._storage import identity, normalize_scope


def _sequence_cut(db, sequence):
    if sequence is None:
        return None
    table, field = sequence
    field = field.rsplit(".", 1)[-1]
    row = db.execute(f"SELECT {field} FROM {table} ORDER BY {field} DESC LIMIT 1").fetchone()
    return row[0] if row else 0


def _scope_page(db, table, field, pending, after, through, limit, *, sequence=None):
    members = f" AND {sequence[1]}<=:cutoff" if sequence else ""

    def last():
        cutoff = _sequence_cut(db, sequence)
        row = db.execute(f"SELECT {field} FROM {table} WHERE {pending} ORDER BY {field} DESC LIMIT 1").fetchone()
        return (row[0] if row else None), cutoff

    through, cutoff = last() if through is None else through
    query = f"""SELECT {field} AS scope_json FROM {table}
        WHERE {pending}{members} AND {field}>:after AND {field}<=:through ORDER BY {field} LIMIT 1"""
    # Seek beyond each scope instead of DISTINCT scanning all of its tasks.
    rows = []
    while through is not None and len(rows) < limit:
        row = db.execute(query, {"after": after, "through": through, "cutoff": cutoff}).fetchone()
        if row is None:
            if not rows and after:
                after = ""
                through, cutoff = last()
                continue
            break
        rows.append(row["scope_json"])
        after = row["scope_json"]
    return rows, (through, cutoff)


def _prune_positions(db, positions, table, field, pending, capacity):
    if len(positions) <= capacity:
        return
    # Inspect faster than new pages can add positions; keep every live cursor.
    keys = list(islice(positions, 2 * capacity))
    values = {f"key_{index}": key for index, key in enumerate(keys)}
    query = " UNION ALL ".join(
        f"SELECT :{name} AS cursor_key WHERE EXISTS(SELECT 1 FROM {table} WHERE {pending} AND {field}=:{name})"
        for name in values)
    active = {row["cursor_key"] for row in db.execute(query, values)}
    # Rotate retained positions without evicting unfinished owner pages.
    for key in keys:
        value = positions.pop(key)
        if key in active:
            positions[key] = value


class AcquisitionDiscovery:
    """Bounded, rotating reads of existing items; cursors only choose polling order."""

    def __init__(self, limit):
        self.limit = limit
        self.scope_after = ""
        self.scope_through = None
        self.control_page = (0, None)
        self.task_after = {}
        self.item_after = {}
        self.selected = set()
        self.prefer_next = True
        self.lock = threading.Lock()

    def pending(self, knowledge, *, preferred=()):
        """Prefer finite (operation_id, scope) pairs without replacing admitted work."""
        with self.lock:
            return self._pending(knowledge, preferred)

    def release(self, ident):
        with self.lock:
            self.selected.discard(ident)

    def _pending(self, knowledge, preferred=()):
        from .acquisition import _ACQUISITION_WORK
        db = knowledge.db
        pending = _ACQUISITION_WORK
        for positions, field in ((self.task_after, "scope_json"), (self.item_after, "key")):
            _prune_positions(db, positions, "knowledge_acquisitions", field, pending, self.limit)
        for ident in tuple(self.selected):
            request = json.loads(ident)
            row = db.execute("SELECT control_state FROM knowledge_acquisitions WHERE key=:key",
                             {"key": identity([request["scope"], request["operation_id"]])}).fetchone()
            if row["control_state"] != "active":
                self.selected.discard(ident)
        # Native work remains admitted after the Python slot is released.
        # Its original source receipt also restores admission after restart.
        request = json_text(db.dialect, "i.progress_json", "parser_execution")
        running = db.execute(f"""SELECT a.operation_id,a.scope_json,i.ordinal
            FROM knowledge_acquisition_items i JOIN knowledge_acquisitions a ON a.key=i.task_key
            WHERE i.done=0 AND {request} IS NOT NULL ORDER BY a.rowid,i.ordinal LIMIT :limit""",
            {"limit": self.limit}).fetchall()
        admitted = {json.dumps({"operation_id": row["operation_id"], "scope": json.loads(row["scope_json"]),
                               "ordinal": row["ordinal"]}, sort_keys=True) for row in running} | self.selected
        remaining = max(0, self.limit - len(admitted))
        if remaining:
            streams = {True: self._preferred(knowledge, preferred, remaining), False: self._new(knowledge, remaining)}
            while len(admitted) < self.limit:
                found = False
                for priority in (self.prefer_next, not self.prefer_next):
                    for _, ident in streams[priority]:
                        if ident in admitted:
                            continue
                        admitted.add(ident)
                        self.selected.add(ident)
                        self.prefer_next = not priority
                        found = True
                        break
                    if found:
                        break
                if not found:
                    break
        admitted.update(json.dumps({"operation_id": row["operation_id"], "scope": json.loads(row["scope_json"]),
                                    "ordinal": None}, sort_keys=True) for row in self._controls(db))
        return [("acquisition", ident) for ident in sorted(admitted)]

    def _controls(self, db):
        prefix = "knowledge-acquisition:"

        def page(after, through):
            return db.execute("""SELECT rowid,operation_id,scope_json FROM knowledge_acquisitions
                WHERE key IN (SELECT substr(owner,:offset) FROM auxiliary_commands
                    WHERE delivered=0 AND operation='work_control' AND owner LIKE :owner)
                AND rowid>:after AND rowid<=COALESCE(:through,rowid)
                ORDER BY rowid LIMIT :limit""", {"offset": len(prefix) + 1, "owner": prefix + "%",
                    "after": after, "through": through, "limit": self.limit + 1}).fetchall()

        after, through = self.control_page
        rows = page(after, through)
        if not rows and after:
            through = None
            rows = page(0, through)
        if len(rows) > self.limit:
            through = through or _sequence_cut(db, ("knowledge_acquisitions", "rowid"))
            self.control_page = (rows[self.limit - 1]["rowid"], through)
        else:
            self.control_page = (0, None)
        return rows[:self.limit]

    def _preferred(self, knowledge, preferred, capacity):
        from .acquisition import _ACQUISITION_WORK
        db = knowledge.db
        acquirer = None
        for operation_id, scope in preferred:
            scope = normalize_scope(scope)
            task = db.execute(f"""SELECT key,rowid,operation_id,workspace_root,control_state
                FROM knowledge_acquisitions WHERE key=:key AND {_ACQUISITION_WORK}""",
                {"key": identity([scope, operation_id])}).fetchone()
            if task is not None:
                if acquirer is None:
                    acquirer = knowledge._acquirer()
                yield from self._items(db, acquirer, task, scope, capacity)

    def _new(self, knowledge, capacity):
        from .acquisition import _ACQUISITION_WORK
        db = knowledge.db
        pending = _ACQUISITION_WORK
        scopes, self.scope_through = _scope_page(db, "knowledge_acquisitions", "scope_json", pending,
            self.scope_after, self.scope_through, capacity, sequence=("knowledge_acquisitions", "rowid"))
        if not scopes:
            self.scope_after = ""
            self.scope_through = None
            self.task_after.clear()
            self.item_after.clear()
            return
        acquirer = knowledge._acquirer()

        def last_task(scope):
            row = db.execute(f"""SELECT rowid FROM knowledge_acquisitions
                WHERE {pending} AND scope_json=:scope ORDER BY rowid DESC LIMIT 1""",
                {"scope": scope}).fetchone()
            return row[0] if row else 0

        for position, scope_json in enumerate(scopes):
            self.scope_after = scope_json
            query = f"""SELECT key,rowid,operation_id,workspace_root,control_state FROM knowledge_acquisitions
                WHERE {pending} AND scope_json=:scope AND rowid>:after AND rowid<=:through ORDER BY rowid LIMIT 1"""
            limit = capacity // len(scopes) + int(position < capacity % len(scopes))
            visited = set()
            # Several small imports can fill this scope's share of the window.
            while limit:
                after, through = self.task_after.get(scope_json, (0, None))
                through = last_task(scope_json) if through is None else through
                params = {"scope": scope_json, "after": after, "through": through}
                task = db.execute(query, params).fetchone()
                if task is None and params["after"]:
                    through = last_task(scope_json)
                    task = db.execute(query, {**params, "after": 0, "through": through}).fetchone()
                if task is None:
                    self.task_after.pop(scope_json, None)
                    break
                if task["rowid"] in visited:
                    break
                visited.add(task["rowid"])
                self.task_after[scope_json] = (task["rowid"], through)
                for item in self._items(db, acquirer, task, json.loads(scope_json), limit):
                    limit -= 1
                    yield item

    def _items(self, db, acquirer, task, scope, capacity):
        request = {"scope": scope, "operation_id": task["operation_id"]}
        if task["control_state"] != "active":
            yield "acquisition", json.dumps({**request, "ordinal": None}, sort_keys=True)
            return
        eligible = acquirer._work_pending(db.dialect, publish_files=bool(task["workspace_root"]))
        eligible += f" AND (done<>0 OR {json_text(db.dialect, 'progress_json', 'parser_execution')} IS NULL)"
        query = f"""SELECT ordinal FROM knowledge_acquisition_items
            WHERE task_key=:key AND ordinal>:after AND {eligible} ORDER BY ordinal LIMIT :limit"""
        params = {"key": task["key"], "after": self.item_after.get(task["key"], -1), "limit": capacity}
        rows = db.execute(query, params).fetchall()
        if not rows and params["after"] != -1:
            rows = db.execute(query, {**params, "after": -1}).fetchall()
        if rows:
            for row in rows:
                self.item_after[task["key"]] = row["ordinal"]
                yield "acquisition", json.dumps({**request, "ordinal": row["ordinal"]}, sort_keys=True)
        else:
            self.item_after.pop(task["key"], None)
            yield "acquisition", json.dumps({**request, "ordinal": None}, sort_keys=True)


def _records(knowledge, source, rows, *, excluded=()):
    observer = None
    if source.kind == "knowledge_semantic":
        from .semantic import KnowledgeSemantic
        observer = KnowledgeSemantic(knowledge)
    elif source.kind == "knowledge_maintenance":
        from .maintenance import KnowledgeMaintenance
        observer = KnowledgeMaintenance(knowledge)
    for row in rows:
        if not row["eligible"]:
            continue
        scope = json.loads(row["scope_json"]) if row["scope_json"] else None
        if source.kind == "knowledge_semantic":
            key = source.kind, json.dumps({"scope": scope}, sort_keys=True)
        elif source.kind in {"knowledge", "knowledge_trace"}:
            key = source.kind, row["id"]
        else:
            key = source.kind, json.dumps({"operation_id": row["id"], "scope": scope}, sort_keys=True)
        if key in excluded:
            continue
        if observer is not None and not next(observer.pending(rows=[row]), None):
            continue
        yield key, scope, row["cursor"]


class KnowledgeDiscovery:
    """Rotate small source pages; cursors choose observation order, not task state."""

    def __init__(self, capacity):
        self.capacity = max(1, capacity)
        self.scope_after = {}
        self.scope_through = {}
        self.item_after = {}

    def _scopes(self, db, source, limit):
        if source.scope is None:
            return [None]
        scopes, through = _scope_page(db, source.table, source.scope, source.pending,
            self.scope_after.get(source.name, ""), self.scope_through.get(source.name), limit, sequence=source.sequence)
        if not scopes:
            self.scope_after.pop(source.name, None)
            self.scope_through.pop(source.name, None)
            self.item_after.pop(source.name, None)
            return []
        self.scope_after[source.name] = scopes[-1]
        self.scope_through[source.name] = through
        return scopes

    @staticmethod
    def _page(db, source, positions):
        queries, values = [], {}
        for index, (scope, after, (through, cutoff), limit) in enumerate(positions):
            suffix = f" ORDER BY {source.cursor} LIMIT :limit_{index}"
            where = f" AND {source.cursor}>:after_{index} AND {source.cursor}<=:through_{index}"
            values.update({f"after_{index}": after, f"through_{index}": through, f"limit_{index}": limit})
            if source.sequence:
                where += f" AND {source.sequence[1]}<=:cutoff_{index}"
                values[f"cutoff_{index}"] = cutoff
            if scope is not None:
                where += f" AND {source.scope}=:scope_{index}"
                values[f"scope_{index}"] = scope
            queries.append("SELECT * FROM (" + source.select(where=where, suffix=suffix) + f") page_{index}")
        return db.execute(source.project(" UNION ALL ".join(queries)), values).fetchall()

    def _rows(self, db, source, limit, *, reserved=()):
        scopes = self._scopes(db, source, limit)
        if not scopes:
            return []
        cursors = {} if source.one_per_scope else self.item_after.setdefault(source.name, {})

        def last(scope):
            where, values = "", {}
            cutoff = _sequence_cut(db, source.sequence)
            if scope is not None:
                where += f" AND {source.scope}=:scope"
                values["scope"] = scope
            row = db.execute(f"""SELECT {source.cursor} FROM {source.table}
                WHERE {source.pending}{where} ORDER BY {source.cursor} DESC LIMIT 1""", values).fetchone()
            return (row[0] if row else ""), cutoff

        positions = []
        occupied = {}
        if source.inflight:
            for row in self._retained(db, source, reserved):
                if row["eligible"]:
                    occupied.setdefault(row["scope_json"], set()).add(row["cursor"])
        for index, scope in enumerate(scopes):
            count = limit // len(scopes) + int(index < limit % len(scopes))
            if source.inflight:
                existing = db.execute(f"""SELECT {source.cursor} FROM {source.table}
                    WHERE {source.inflight} AND {source.scope}=:scope
                    ORDER BY {source.cursor} LIMIT :capacity""", {"scope": scope, "capacity": self.capacity})
                owners = occupied.get(scope, set()) | {row[0] for row in existing}
                count = min(count, max(0, self.capacity - len(owners)))
            if not count:
                continue
            after, through = cursors.get(scope, ("", None))
            through = last(scope) if through is None else through
            positions.append((scope, after, through, count))
        if not positions:
            return []
        rows = self._page(db, source, positions)
        seen = {row["scope_json"] if source.scope else None for row in rows}
        restart = [(scope, "", last(scope), count) for scope, after, _, count in positions
                   if scope not in seen and after]
        if restart:
            rows.extend(self._page(db, source, restart))
        bounds = {scope: through for scope, _, through, _ in positions + restart}
        latest = {}
        for row in rows:
            scope = row["scope_json"] if source.scope else None
            latest[scope] = max(latest.get(scope, ""), row["cursor"])
        cursors.update((scope, (after, bounds[scope])) for scope, after in latest.items())
        for scope, *_ in positions:
            if scope not in latest:
                cursors.pop(scope, None)
        return rows

    def _retained(self, db, source, retained):
        values = {}
        for key in retained:
            if key[0] != source.kind:
                continue
            if source.kind in {"knowledge", "knowledge_trace"}:
                cursor = key[1]
            else:
                request = json.loads(key[1])
                scope = normalize_scope(request["scope"])
                cursor = identity(scope if source.kind in {"knowledge_semantic", "knowledge_maintenance"}
                                  else [scope, request["operation_id"]])
            values["id_" + str(len(values))] = cursor
        if not values:
            return []
        where = f" AND {source.cursor} IN ({','.join(':' + name for name in values)})"
        return db.execute(source.project(source.select(where=where)), values).fetchall()

    def pending(self, knowledge, *, scopes=None, acquisitions=None, active=(), retained=()):
        from .work_sources import sources
        work, seen, locations, counts = [], set(), {}, {}
        definitions = sources(knowledge.db.dialect)
        for source in definitions:
            if source.scope is not None:
                _prune_positions(knowledge.db, self.item_after.get(source.name, {}),
                                 source.table, source.scope, source.pending, self.capacity)

        def append(source, rows, excluded):
            for key, scope, _ in _records(knowledge, source, rows, excluded=excluded):
                if key in seen:
                    continue
                work.append(key)
                seen.add(key)
                counts[source.name] = counts.get(source.name, 0) + 1
                if key[0] in {"knowledge", "knowledge_trace"} and scope is not None:
                    locations[key] = scope

        for source in definitions:
            append(source, self._retained(knowledge.db, source, retained), active)
        reserved = set(active) | set(retained)
        for source in definitions:
            allowance = self.capacity - counts.get(source.name, 0)
            if allowance > 0:
                rows = self._rows(knowledge.db, source, allowance, reserved=reserved)
                append(source, rows, reserved)
        if acquisitions is not None:
            work.extend(acquisitions.pending(knowledge))
        if scopes is not None:
            scopes.update(locations)
        return work


def pending(knowledge, *, scopes=None, acquisitions=None):
    """Enumerate owners for explicit callers; the Worker uses bounded discovery."""
    from .work_sources import sources
    for source in sources(knowledge.db.dialect):
        rows = knowledge.db.execute(source.project(source.select(suffix=f" ORDER BY {source.cursor}")))
        for key, scope, _ in _records(knowledge, source, rows):
            if scopes is not None and key[0] in {"knowledge", "knowledge_trace"} and scope is not None:
                scopes[key] = scope
            yield key
    yield from (acquisitions.pending(knowledge) if acquisitions is not None else
                (("acquisition", json.dumps(item, sort_keys=True)) for item in knowledge.pending_acquisitions()))
