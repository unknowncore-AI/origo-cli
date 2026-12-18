from contextlib import closing, contextmanager
from dataclasses import dataclass, replace
import json
from pathlib import Path
import sys
from time import monotonic

import sqlalchemy as sa

from aros_research.run_projection import spec_control_projection, snapshot_control_projection
from aros_research.ttcs.run_projection import control_projection

from .config import StorageConfig
from .connection import connect
from .heads import HEADS
from .migration import _current_heads, _includes, _schema_lock_key


@dataclass(frozen=True)
class RunControlTable:
    name: str
    key: str
    columns: str
    revision: str


RESEARCH_RUNS = RunControlTable("research_runs", "id", "spec,snapshot", "research_0039")
AUXILIARY_RUNS = RunControlTable("auxiliary_runs", "rowid", "spec,snapshot,observations", "auxiliary_0002")
FINAL_TAIL_LIMIT = 128


def _fill_row(connection, table, key, *, skip_locked=False):
    row = connection.execute(sa.text(f"SELECT {table.columns} FROM {table.name} "
        f"WHERE {table.key}=:key AND control_data IS NULL"
        + (" FOR UPDATE SKIP LOCKED" if skip_locked else "")), {"key": key}).mappings().first()
    if row is None:
        return 0
    spec = json.loads(row["spec"])
    snapshot = json.loads(row["snapshot"]) if row["snapshot"] else None
    value = (control_projection(spec, snapshot, json.loads(row["observations"]))
        if table == AUXILIARY_RUNS else {
            "spec": spec_control_projection(spec), "snapshot": snapshot_control_projection(snapshot)})
    connection.execute(sa.text(f"UPDATE {table.name} SET control_data=:value WHERE {table.key}=:key"),
        {"key": key, "value": json.dumps(value, ensure_ascii=True, separators=(",", ":"))})
    return 1


def finish_control_data(connection, table):
    connection.execute(sa.text(f"ALTER TABLE {table.name} ADD COLUMN IF NOT EXISTS control_data TEXT"))
    keys = connection.execute(sa.text(f"SELECT {table.key} FROM {table.name} "
        f"WHERE control_data IS NULL ORDER BY {table.key} LIMIT {FINAL_TAIL_LIMIT + 1}")).scalars().all()
    if len(keys) > FINAL_TAIL_LIMIT:
        raise RuntimeError(f"{table.name} needs prepare-state-indexes before upgrading Research state")
    for key in keys:
        _fill_row(connection, table, key)
    connection.execute(sa.text(f"DROP TRIGGER IF EXISTS {table.name}_control_dirty ON {table.name}"))
    connection.execute(sa.text(f"DROP FUNCTION IF EXISTS {table.name}_control_dirty()"))
    connection.execute(sa.text(f"DROP INDEX IF EXISTS {table.name}_control_pending"))
    connection.execute(sa.text(f"ALTER TABLE {table.name} ALTER COLUMN control_data SET DEFAULT '{{}}', "
                               "ALTER COLUMN control_data SET NOT NULL"))


@contextmanager
def _schema_preparation(db):
    key = _schema_lock_key(db.target.schema)
    acquired = False
    try:
        db.execute("SELECT pg_advisory_lock(:key)", {"key": key})
        acquired = True
        yield
    finally:
        if acquired and not db.connection.invalidated:
            try:
                db.execute("SELECT pg_advisory_unlock(:key)", {"key": key})
            except BaseException:
                db.connection.invalidate()
                raise
        elif not acquired:
            db.connection.invalidate()


def _install_preparation(db, table):
    installed = db.execute("SELECT 1 FROM pg_trigger WHERE tgrelid=to_regclass(:table) AND tgname=:trigger",
        {"table": table.name, "trigger": table.name + "_control_dirty"}).fetchone()
    if not installed:
        with db.transaction(write=True, owner=("migration", "control_data")):
            db.execute("SET LOCAL lock_timeout='1s'")
            db.execute(f"ALTER TABLE {table.name} ADD COLUMN IF NOT EXISTS control_data TEXT")
            db.execute(f"CREATE OR REPLACE FUNCTION {table.name}_control_dirty() RETURNS trigger "
                       "LANGUAGE plpgsql AS $$ BEGIN NEW.control_data := NULL; RETURN NEW; END $$")
            db.execute(f"CREATE TRIGGER {table.name}_control_dirty BEFORE UPDATE OF {table.columns} "
                       f"ON {table.name} FOR EACH ROW EXECUTE FUNCTION {table.name}_control_dirty()")
    index = table.name + "_control_pending"
    valid = db.execute("SELECT indisvalid FROM pg_index WHERE indexrelid=to_regclass(:name)",
                       {"name": index}).fetchone()
    if not valid or not valid[0]:
        previous = db.execute("SHOW lock_timeout").fetchone()[0]
        try:
            db.execute("SET lock_timeout=0")
            if valid:
                db.execute(f"DROP INDEX CONCURRENTLY {index}")
            db.execute(f"CREATE INDEX CONCURRENTLY {index} ON {table.name} ({table.key}) "
                       "WHERE control_data IS NULL")
        finally:
            if not db.connection.invalidated:
                db.execute("SELECT set_config('lock_timeout', :timeout, false)", {"timeout": previous})


def _prepare_table(db, domain, table, progress):
    if not db.execute("SELECT to_regclass(:name)", {"name": table.name}).fetchone()[0]:
        return None
    with _schema_preparation(db):
        if _includes(_current_heads(db), table.revision):
            return {"domain": domain, "prepared": 0, "remaining": 0}
        _install_preparation(db, table)
        prepared, after = 0, None
        through = db.execute(f"SELECT MAX({table.key}) FROM {table.name}").fetchone()[0]
        progress({"domain": domain, "phase": "prepare", "prepared": prepared})
        while through is not None:
            keys = db.execute(f"SELECT {table.key} FROM {table.name} WHERE control_data IS NULL "
                f"AND {table.key}<=:through " + (f"AND {table.key}>:after " if after is not None else "")
                + f"ORDER BY {table.key} LIMIT 32", {"through": through, "after": after}).fetchall()
            if not keys:
                break
            for key in keys:
                with db.transaction(write=True, owner=("migration", "control_data")):
                    prepared += _fill_row(db.connection, table, key[0], skip_locked=True)
                progress({"domain": domain, "phase": "prepare", "prepared": prepared})
            after = keys[-1][0]
        remaining = db.execute(f"SELECT COUNT(*) FROM {table.name} WHERE control_data IS NULL").fetchone()[0]
        result = {"domain": domain, "prepared": prepared, "remaining": remaining}
        progress({**result, "phase": "prepared"})
        return result


def prepare_state_indexes(data_dir, *, config=None, statement_timeout_seconds=3600, progress=None):
    config = config or StorageConfig.from_environment()
    result = {"storage": config.kind, "domains": [], "ready": True}
    if config.kind != "postgres":
        return result
    timeout_config = replace(config, operation_timeout_ms=statement_timeout_seconds * 1000)
    for domain in HEADS:
        if domain == "libraries":
            continue
        target = timeout_config.target(Path(data_dir) / (domain + ".sqlite"), domain)
        with closing(connect(target, migration=True)) as db, db.session():
            db.execute("SELECT set_config('lock_timeout', :timeout, false)",
                       {"timeout": str(config.operation_timeout_ms)})
            item = _prepare_table(db, domain, RESEARCH_RUNS if domain == "research" else AUXILIARY_RUNS,
                                  progress or (lambda value: None))
            if item is not None:
                result["domains"].append(item)
    for item in result["domains"]:
        domain = item["domain"]
        table = RESEARCH_RUNS if domain == "research" else AUXILIARY_RUNS
        target = timeout_config.target(Path(data_dir) / (domain + ".sqlite"), domain)
        with closing(connect(target, migration=True)) as db:
            item["remaining"] = db.execute(f"SELECT COUNT(*) FROM {table.name} WHERE control_data IS NULL").fetchone()[0]
        result["ready"] = result["ready"] and item["remaining"] <= FINAL_TAIL_LIMIT
        if progress:
            progress({**item, "phase": "ready" if item["remaining"] <= FINAL_TAIL_LIMIT else "pending"})
    return result


class PreparationProgress:
    def __init__(self):
        self.started = monotonic()
        self.previous = None
        self.reported = self.started

    def __call__(self, value):
        now = monotonic()
        phase = (value["domain"], value["phase"])
        if phase != self.previous or now - self.reported >= 1:
            print(json.dumps({**value, "elapsed_ms": round((now - self.started) * 1000)}), file=sys.stderr, flush=True)
            self.previous, self.reported = phase, now
