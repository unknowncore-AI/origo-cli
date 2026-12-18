"""Freeze an explicitly handed-off v08 export without opening its old owners."""
from contextlib import closing
from hashlib import file_digest, sha256
import json
from pathlib import Path
import shutil
import sqlite3
import tarfile
import tempfile

from .core.store import encode, identity
from .legacy import _rows, inspect_v08
from .storage.sqlite import connect_sqlite


TABLES = ("messages", "llm_calls", "operator_messages", "active_listening_requests",
          "spirit_work", "spirit_operations", "spirit_events", "spirit_memories", "daemon_events")


def database(path):
    db = connect_sqlite(path, readonly=True)
    db.row_factory = sqlite3.Row
    db.execute("BEGIN")
    return db


def exported_path(root, path):
    if not path.resolve().is_relative_to(root.resolve()):
        raise ValueError("Runtime export points outside its offline source directory")
    return path


def read(source, runtime_source=None, *, source_session=None):
    source = Path(source)
    sid = source_session or source.name
    result = inspect_v08(source, source_session=sid)
    with closing(database(source / "session.db")) as db:
        result["records"] = {name: _rows(db, name) for name in TABLES}
    result["runtime"] = {"provided": False, "managed_tasks": [], "tool_calls": [], "requests": [],
                         "pending_results": [], "pending_observations": [], "source_coverage": []}
    if runtime_source is not None:
        runtime = Path(runtime_source)
        paths = [runtime / "runtime.sqlite3", runtime / "session_state" / (sha256(sid.encode()).hexdigest() + ".sqlite3")]
        tables = set()
        for path in paths:
            exported_path(runtime, path)
            if not path.is_file():
                result["runtime"]["source_coverage"].append({"path":path.relative_to(runtime).as_posix(), "status":"missing_database"})
                continue
            with closing(database(path)) as db:
                for table, owner in (("managed_tasks", "owner_session_id"), ("tool_calls", "session_id")):
                    if db.execute("SELECT 1 FROM sqlite_master WHERE name=?", (table,)).fetchone():
                        tables.add(table)
                        rows = [dict(row) for row in db.execute(f'SELECT * FROM "{table}" WHERE "{owner}"=?', (sid,))]
                        result["runtime"]["source_coverage"].append({"path":path.relative_to(runtime).as_posix(),
                            "table":table, "status":"present", "session_records":len(rows)})
                        if table == "tool_calls":
                            for row in rows:
                                row["_legacy_observation_ref"] = f"op1:{path.stem}:{row['id']}" if path.parent.name == "session_state" else row["id"]
                        result["runtime"][table].extend(rows)
                    else:
                        result["runtime"]["source_coverage"].append({"path":path.relative_to(runtime).as_posix(), "table":table, "status":"missing_table"})
        result["runtime"]["provided"] = {"managed_tasks", "tool_calls"} <= tables
        result["runtime"]["missing_tables"] = sorted({"managed_tasks", "tool_calls"} - tables)
        requests = runtime / "session_traces" / sid / "requests"
        for path in sorted(requests.glob("step_*/turn_*/request.json")):
            payload = json.loads(exported_path(runtime, path).read_text(encoding="utf-8"))
            if payload.get("session_id") != sid:
                raise ValueError("Private request export belongs to another Session")
            if payload.get("owner", "core") != "core":
                continue
            if (type(payload.get("step_id")) is not int or type(payload.get("turn_number")) is not int
                    or payload["turn_number"] <= 0 or not isinstance(payload.get("messages"), list)
                    or not isinstance(payload.get("system_prompt"), str)):
                raise ValueError("Incomplete private Core request export")
            result["runtime"]["requests"].append(payload)
        for task in result["runtime"]["managed_tasks"]:
            path = runtime / "pending_results" / (task["task_id"] + ".json")
            exported_path(runtime, path)
            if path.is_file():
                result["runtime"]["pending_results"].append(json.loads(path.read_text(encoding="utf-8")))
        for observation in result["runtime"]["tool_calls"]:
            ref = observation["_legacy_observation_ref"]
            if isinstance(ref, str):
                _, key, row_id = ref.split(":")
                names = [f"observation_v3-{key}-{row_id}.json"]
            else:
                names = [f"observation-{ref}.json", f"observation_v2-{ref}.json"]
            for name in names:
                path = runtime / "pending_results" / name
                exported_path(runtime, path)
                if path.is_file():
                    payload = json.loads(path.read_text(encoding="utf-8"))
                    if payload.get("observation_id") != ref:
                        raise ValueError("Pending observation receipt has another source identity")
                    result["runtime"]["pending_observations"].append(payload)
    return result


def digest(value):
    return sha256(encode(value).encode()).hexdigest()


def _frozen(service, key):
    row = service.store.one("SELECT frozen FROM research_legacy_imports WHERE command_id=:key", {"key": key})
    if row["frozen"] is None:
        raise ValueError("Pending continuation has no private frozen source; reconcile its original import before retrying")
    return json.loads(row["frozen"])


def _retain(service, key, capture_command, update):
    with service.store.transaction(owner=("legacy_import", key)):
        saved = _frozen(service, key)
        if saved["capture_command"] != capture_command:
            raise ValueError("Continuation source preparation changed; retry the original command")
        if "prepared" not in saved:
            saved.update(update)
            service.db.execute("UPDATE research_legacy_imports SET frozen=:frozen WHERE command_id=:key",
                               {"key": key, "frozen": encode(saved)})
        return saved


def _extract(gateway, snapshot, target):
    target.mkdir()
    with gateway.capture_directory(".", snapshot_id=snapshot["snapshot_id"]) as response:
        with tarfile.open(fileobj=response, mode="r|") as archive:
            for member in archive:
                relative = Path(member.name)
                if relative.is_absolute() or ".." in relative.parts:
                    raise ValueError("Captured continuation contains an invalid member path")
                path = target / relative
                if member.isdir():
                    path.mkdir(parents=True, exist_ok=True)
                elif member.isfile():
                    path.parent.mkdir(parents=True, exist_ok=True)
                    with archive.extractfile(member) as source, path.open("xb") as output:
                        shutil.copyfileobj(source, output, 1024 * 1024)
                else:
                    raise ValueError("Export symbolic links as independent files before transferring workspace ownership")


def freeze(service, source, request, key, *, prepare):
    saved = _frozen(service, key)
    if "prepared" in saved:
        return saved
    command = saved["capture_command"]
    root = Path(request["workspace_root"])
    for kind, path in (("source", source), ("runtime", request.get("runtime_source"))):
        if path is not None and kind + "_snapshot" not in saved:
            relative = Path(path).relative_to(root).as_posix()
            snapshot = service.gateway.snapshot_workspace(relative, command + ":" + kind)
            saved = _retain(service, key, command, {kind + "_snapshot": snapshot})
    if "prepared" in saved:
        return saved
    try:
        with tempfile.TemporaryDirectory(prefix=".continuation-", dir=service.db.target.local_path.parent) as temporary:
            stage = Path(temporary) / "source"
            _extract(service.gateway, saved["source_snapshot"], stage)
            runtime = None
            if saved.get("runtime_snapshot"):
                runtime = Path(temporary) / "runtime"
                _extract(service.gateway, saved["runtime_snapshot"], runtime)
            files = {}
            for path in sorted(stage.rglob("*")):
                if path.is_file():
                    with path.open("rb") as stream:
                        files[path.relative_to(stage).as_posix()] = file_digest(stream, "sha256").hexdigest()
            normalized = Path(temporary) / "session.db"
            with closing(database(stage / "session.db")) as original, closing(connect_sqlite(normalized)) as archive:
                original.backup(archive)
            for name in ("session.db-wal", "session.db-shm"):
                (stage / name).unlink(missing_ok=True)
            normalized.replace(stage / "session.db")
            source_session = Path(saved["source_snapshot"]["relative_path"]).name
            material = read(stage, runtime, source_session=source_session)
            source_sha256 = digest({"material": material, "files": files})
            prepared = prepare(material, stage, source_sha256)
            return _retain(service, key, command, {"request": request, "material": material,
                "files": files, "source_sha256": source_sha256, "prepared": prepared})
    except (ValueError, sqlite3.DatabaseError, tarfile.TarError):
        with service.store.transaction(owner=("legacy_import", key)):
            current = _frozen(service, key)
            if current["capture_command"] == command and "prepared" not in current:
                service.db.execute("UPDATE research_legacy_imports SET frozen=:frozen WHERE command_id=:key",
                    {"key": key, "frozen": encode({"capture_command": identity("legacy-capture")})})
        raise


def exact_file(root, ref, source_session):
    """Resolve only the exported Session's original path namespace."""
    root = Path(root).resolve()
    value = str(ref).replace("\\", "/")
    marker = f"Sessions/{source_session}/"
    if marker in value:
        value = value.split(marker, 1)[1]
    path = (root / value).resolve()
    if not path.is_relative_to(root) or not path.is_file():
        raise ValueError(f"Original continuation content is unavailable: {ref}")
    return path.read_text(encoding="utf-8")
