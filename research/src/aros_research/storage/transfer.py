"""Offline, resumable SQLite source cuts imported by the existing domain owners."""
from __future__ import annotations

from contextlib import closing, ExitStack
import base64
from datetime import datetime, timezone
from hashlib import sha256
import json
from pathlib import Path
import os
from uuid import uuid4

import sqlalchemy as sa
from alembic.script import ScriptDirectory

from .config import StorageConfig, StorageConfigurationError
from .connection import connect
from .heads import HEADS
from .migration import migrate
from .source import fence_path, source_fence, source_lease
from .sqlite import connect_sqlite


DOMAINS = {domain: ("imports/libraries.sqlite" if domain == "libraries" else domain + ".sqlite", head)
           for domain, head in HEADS.items()}
DERIVED_MEMORY_TABLES = {
    root + suffix for root in ("long_memory_search", "long_memory_substrings")
    for suffix in ("", "_data", "_idx", "_content", "_docsize", "_config")
} | {"long_memory_substring_terms"}
CONTROL_TABLES = {"alembic_version", "aros_storage_owners", "aros_storage_imports"}


class ImportConflict(ValueError):
    """Destination content conflicts with a frozen source; neither is replaced."""


def _encoded(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def _digest(path):
    digest = sha256()
    with path.open("rb") as source:
        while block := source.read(1024 * 1024):
            digest.update(block)
    return digest.hexdigest()


def _atomic_json(path, value):
    staged = path.with_suffix(".pending")
    with staged.open("w", encoding="utf-8") as output:
        output.write(_encoded(value))
        output.flush()
        os.fsync(output.fileno())
    staged.replace(path)
    if os.name != "nt":
        descriptor = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)


def _source_signature(path):
    """Logical SQLite cut identity, unaffected by WAL checkpoint/file headers."""
    engine = sa.create_engine("sqlite+pysqlite://",
        creator=lambda: connect_sqlite(path, readonly=True), poolclass=sa.pool.NullPool)
    digest = sha256()

    def add(value):
        encoded = _encoded([{"blob": base64.b64encode(item).decode("ascii")} if isinstance(item, bytes)
                            else {"float": item.hex()} if isinstance(item, float) else item for item in value]).encode()
        digest.update(len(encoded).to_bytes(8, "big"))
        digest.update(encoded)

    try:
        with engine.connect() as db:
            db.exec_driver_sql("BEGIN")
            for row in db.exec_driver_sql("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name"):
                add(row)
            names = [row[0] for row in db.exec_driver_sql("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")]
            for name in names:
                table = sa.Table(name, sa.MetaData(), autoload_with=db)
                add([name])
                for row in db.execute(sa.select(table).order_by(*table.c)):
                    add(row)
    finally:
        engine.dispose()
    return digest.hexdigest()


def _tables(source, domain):
    names = sa.inspect(source.connection).get_table_names()
    return [name for name in names if not name.startswith("sqlite_") and name not in CONTROL_TABLES
            and not (domain == "long_memory" and name in DERIVED_MEMORY_TABLES)]


def export_cut(data_dir: Path, config: StorageConfig):
    """The launcher has drained writers before this explicit offline operation."""
    data_dir = Path(data_dir).resolve()
    state_dir = data_dir / "storage-migration"
    state_dir.mkdir(parents=True, exist_ok=True)
    marker = state_dir / "source.json"
    paths = [(domain, (data_dir / filename).resolve(), revision) for domain, (filename, revision) in DOMAINS.items()]
    with ExitStack() as leases:
        # Lock absent registered paths too: a concurrent constructor may not
        # create a new domain while an offline cut is being established.
        for _, path, _ in sorted(paths, key=lambda item: str(item[1])):
            leases.enter_context(source_lease(path, offline=True))
        if marker.is_file():
            saved = json.loads(marker.read_text(encoding="utf-8"))
            if saved["namespace"] != config.namespace:
                raise ImportConflict("This source cut was prepared for another storage namespace")
            for entry in saved["domains"]:
                signature = entry.get("source_sha256") or _source_signature(entry["snapshot"])
                if _source_signature(entry["source_path"]) != signature:
                    raise ImportConflict("SQLite source changed after its frozen cut; refusing to import stale history")
            return saved
        existing = [source_fence(path) for _, path, _ in paths]
        identities = {(item["cut_id"], item["namespace"]) for item in existing if item}
        if len(identities) > 1 or any(namespace != config.namespace for _, namespace in identities):
            raise ImportConflict("SQLite sources belong to a different migration cut or namespace")
        cut_id = next(iter(identities))[0] if identities else "cut_" + uuid4().hex
        directory = state_dir / cut_id
        directory.mkdir(exist_ok=True)
        present = [(domain, path, revision) for domain, path, revision in paths if path.is_file() and path.stat().st_size]
        if not present:
            raise ValueError("No Research SQLite domain state was found to migrate")
        # Persist before copying; a crash cannot reopen a source to new writes.
        # Fencing absent domain paths also prevents partial SQLite re-creation.
        for _, path, _ in paths:
            _atomic_json(fence_path(path), {"source_path": str(path), "cut_id": cut_id, "namespace": config.namespace})
        manifest = {"schema": "research-storage-cut.v1", "cut_id": cut_id, "namespace": config.namespace,
                    "created_at": datetime.now(timezone.utc).isoformat(), "domains": []}
        for domain, path, revision in present:
            snapshot = directory / DOMAINS[domain][0]
            snapshot.parent.mkdir(parents=True, exist_ok=True)
            staged = snapshot.with_suffix(".copying")
            with closing(connect_sqlite(path, readonly=True)) as source:
                with closing(connect_sqlite(staged)) as destination:
                    source.backup(destination)
            # Run each owner's data migrations on the copy before freezing it.
            # Empty destination migrations cannot backfill rows imported later.
            with closing(connect(staged)) as copied:
                migrate(copied, revision)
            staged.replace(snapshot)
            with closing(connect(snapshot)) as db:
                tables = _tables(db, domain)
                counts = {}
                for name in tables:
                    table = sa.Table(name, sa.MetaData(), autoload_with=db.connection)
                    counts[name] = db.execute(sa.select(sa.func.count()).select_from(table)).fetchone()[0]
                sequences = {row[0]: row[1] for row in db.execute("SELECT name,seq FROM sqlite_sequence")} if "sqlite_sequence" in {
                    row[0] for row in db.execute("SELECT name FROM sqlite_master WHERE type='table'")} else {}
            manifest["domains"].append({"domain": domain, "source_path": str(path), "snapshot": str(snapshot),
                "sha256": _digest(snapshot), "source_sha256": _source_signature(path),
                "revision": revision, "tables": counts, "sequences": sequences})
        _atomic_json(marker, manifest)
        return manifest


def _receipt(db, cut_id):
    row = db.execute("SELECT manifest FROM aros_storage_imports WHERE cut_id=:cut", {"cut": cut_id}).fetchone()
    return json.loads(row[0]) if row else None


def assert_import_complete(data_dir, config):
    """Application admission requires the whole frozen cut, not just Core SQL."""
    if config.kind != "postgres":
        return
    root = Path(data_dir).resolve()
    marker = root / "storage-migration/source.json"
    if not marker.is_file():
        if any((root / filename).is_file() and (root / filename).stat().st_size for filename, _ in DOMAINS.values()):
            raise StorageConfigurationError("Existing SQLite state requires explicit storage migration before starting Research")
        return
    cut = json.loads(marker.read_text(encoding="utf-8"))
    if cut["namespace"] != config.namespace:
        raise StorageConfigurationError("The frozen source belongs to another PostgreSQL namespace")
    for entry in cut["domains"]:
        target = config.target(entry["source_path"], entry["domain"])
        with closing(connect(target, migration=True)) as db:
            table = db.execute("SELECT to_regclass(:name)", {"name": target.schema + ".aros_storage_imports"}).fetchone()[0]
            receipt = _receipt(db, cut["cut_id"]) if table else None
            if not receipt or receipt["source"] != entry or receipt["namespace"] != config.namespace:
                raise StorageConfigurationError("The explicit Research source cut is not fully imported; complete migration before starting writers")


def import_domain(config, cut, entry):
    target = config.target(entry["source_path"], entry["domain"])
    with closing(connect(target, migration=True)) as destination:
        migrate(destination, entry["revision"])
        previous = _receipt(destination, cut["cut_id"])
        expected = {"cut_id": cut["cut_id"], "namespace": cut["namespace"], "source": entry}
        if previous:
            if previous["source"] != expected["source"] or previous["namespace"] != expected["namespace"]:
                raise ImportConflict("A source-cut identity already names different imported content")
            return previous
        snapshot = Path(entry["snapshot"])
        if _digest(snapshot) != entry["sha256"]:
            raise ImportConflict("The frozen SQLite source cut changed; import was not attempted")
        target_metadata = sa.MetaData()
        with destination.session():
            target_metadata.reflect(destination.connection)
        missing = set(entry["tables"]) - set(target_metadata.tables)
        if missing:
            raise ImportConflict("No declared PostgreSQL migration for source tables: " + ", ".join(sorted(missing)))
        with closing(connect(snapshot)) as source:
            source_metadata = sa.MetaData()
            source_metadata.reflect(source.connection, only=list(entry["tables"]))
            with destination.transaction(write=True, owner=("storage_import", entry["domain"])):
                previous = _receipt(destination, cut["cut_id"])
                if previous:
                    if previous["source"] != entry:
                        raise ImportConflict("A source-cut identity already names different imported content")
                    return previous
                counts = {}
                # FK order comes from the declared target schema, not source SQL text.
                for table in target_metadata.sorted_tables:
                    if table.name not in entry["tables"]:
                        continue
                    old = source_metadata.tables[table.name]
                    legacy_dialogue = (table.name == "research_dialogue_captures"
                                       and "payload" in old.c and "payload" not in table.c)
                    unknown = set(old.c.keys()) - set(table.c.keys())
                    if legacy_dialogue:
                        unknown.remove("payload")
                    if unknown:
                        raise ImportConflict(f"Unmapped source columns in {table.name}: {', '.join(sorted(unknown))}")
                    fields = list(old.c)
                    if "rowid" in table.c and "rowid" not in old.c:
                        fields.append(sa.literal_column("rowid").label("rowid"))
                    count = 0
                    for row in source.execute(sa.select(*fields).select_from(old)):
                        values = dict(row)
                        body = values.pop("payload") if legacy_dialogue else None
                        if (table.name == "knowledge_overviews" and "completion_seq" in table.c
                                and "completion_seq" not in old.c):
                            # Frozen older cuts bypass the destination migration's
                            # backfill, because their rows arrive after it ran.
                            published = values["status"] in {"ready", "partial"} and (
                                json.loads(values["result_json"] or "{}").get("overview_ref") or {}).get("version_id")
                            values["completion_seq"] = values["rowid"] if published else None
                        keys = [column for column in table.primary_key.columns]
                        existing = destination.execute(sa.select(table).where(*(
                            column == values[column.name] for column in keys))).fetchone()
                        if existing is None:
                            destination.execute(sa.insert(table).values(**values))
                        elif any(existing[name] != value for name, value in values.items()):
                            raise ImportConflict(f"Existing {table.name} identity has different content; import rolled back")
                        if legacy_dialogue:
                            payloads = target_metadata.tables["research_dialogue_payloads"]
                            saved = destination.execute(sa.select(payloads.c.payload).where(payloads.c.id == values["id"])).fetchone()
                            if saved is None:
                                destination.execute(sa.insert(payloads).values(id=values["id"], payload=body))
                            elif saved["payload"] != body:
                                raise ImportConflict("Existing dialogue body differs from the frozen source; import rolled back")
                        count += 1
                    if count != entry["tables"][table.name]:
                        raise ImportConflict("Source-cut row counts no longer match the manifest")
                    counts[table.name] = count
                    for column in table.c:
                        if column.identity is None:
                            continue
                        sequence = destination.execute("SELECT pg_get_serial_sequence(:table,:column)",
                            {"table": f"{target.schema}.{table.name}", "column": column.name}).fetchone()[0]
                        maximum = destination.execute(sa.select(sa.func.max(column))).fetchone()[0] or 0
                        sequence_value = destination.execute("""SELECT last_value FROM pg_sequences
                            WHERE schemaname=:schema AND sequencename=(SELECT relname FROM pg_class
                            WHERE oid=CAST(:sequence AS regclass))""",
                            {"schema": target.schema, "sequence": sequence}).fetchone()[0] or 0
                        high_water = max(maximum, sequence_value, entry["sequences"].get(table.name, 0))
                        if high_water:
                            destination.execute("SELECT setval(CAST(:sequence AS regclass),:value,true)",
                                {"sequence": sequence, "value": high_water}).fetchone()
                if entry["domain"] == "long_memory":
                    from aros_research.long_memory.postgres import rebuild_search
                    rebuild_search(destination)
                receipt = {**expected, "tables": counts, "imported_at": datetime.now(timezone.utc).isoformat()}
                destination.execute("""INSERT INTO aros_storage_imports(cut_id,source_path,manifest,imported_at)
                    VALUES(:cut,:source,:manifest,:time)""", {"cut": cut["cut_id"], "source": entry["source_path"],
                    "manifest": _encoded(receipt), "time": receipt["imported_at"]})
                return receipt


def migrate_state(data_dir, *, config=None):
    config = config or StorageConfig.from_environment()
    if config.kind != "postgres":
        raise StorageConfigurationError("The migration destination must explicitly select PostgreSQL")
    scripts = ScriptDirectory(str(Path(__file__).with_name("migrations")))
    marker = Path(data_dir) / "storage-migration/source.json"
    revisions = ([entry["revision"] for entry in json.loads(marker.read_text(encoding="utf-8"))["domains"]]
                 if marker.is_file() else [revision for filename, revision in DOMAINS.values()
                    if (Path(data_dir) / filename).is_file() and (Path(data_dir) / filename).stat().st_size])
    for revision in revisions:
        scripts.get_revision(revision)
    cut = export_cut(Path(data_dir), config)
    receipts = [import_domain(config, cut, entry) for entry in cut["domains"]]
    result = {"owner": "research", "state": "imported", "cut_id": cut["cut_id"],
              "namespace": config.namespace, "domains": receipts}
    # PostgreSQL receipts, not this convenience marker, decide retry outcomes.
    _atomic_json(Path(data_dir) / "storage-migration" / "receipt.json", result)
    return result
