"""Read-only v08 import into an independent research Session and file tree."""
from contextlib import closing
import json
from pathlib import Path
import shutil
import sqlite3
import tempfile

from .core.store import encode, validate_session_id
from .core.session_ids import allocate_session_id
from .legacy_conversation import conversation
from .storage.sqlite import connect_sqlite


def _rows(db, table):
    if db.execute("SELECT name FROM sqlite_master WHERE type='table' AND name=?", (table,)).fetchone() is None:
        return []
    return [dict(row) for row in db.execute(f'SELECT * FROM "{table}"')]


def _text(path):
    return path.read_text(encoding="utf-8") if path.is_file() else ""


def _document(value):
    try:
        return json.loads(value)
    except (ValueError, TypeError):
        return value


def compatible_mode(mode):
    mode = {"report":"writing", "proof":"discovery", "":"discovery", None:"discovery"}.get(mode, mode)
    if mode not in {"discovery", "coding", "writing"}:
        raise ValueError("Select a supported research mode for this legacy Session")
    return mode


def inspect_v08(source, *, source_session=None):
    source = Path(source).resolve()
    source_session = source_session or source.name
    database = source / "session.db"
    with closing(connect_sqlite(database, readonly=True)) as db:
        db.row_factory = sqlite3.Row
        db.execute("BEGIN")
        metadata = {row["key"]: row["value"] for row in _rows(db, "session_metadata")}
        relays = {row["step_id"]: row for row in _rows(db, "cell_relays")}
        steps = []
        for row in sorted(_rows(db, "agent_steps"), key=lambda item: item["step_id"]):
            record = _document(relays.get(row["step_id"], {}).get("raw_json"))
            steps.append({"id": f"v08:{source_session}:{row['step_id']}", "source_session_id": source_session,
                          "ordinal": row["step_id"], "role": row["agent_role"], "phase": row["stage"],
                          "status": row["status"], "meta_trace": record, "artifacts": [],
                          "source_record": row, "relay": relays.get(row["step_id"]),
                          "coverage": "complete_meta_trace" if isinstance(record, dict) and record.get("Method") == "Meta-Trace" else "legacy_record"})
        memories = {name: _rows(db, name) for name in ("dense_traces", "sparse_traces", "condensed_traces", "lut_entries")}
        conversations = _rows(db, "operator_messages")
        requests = _rows(db, "active_listening_requests")
        pending = [row for row in requests if row.get("status") not in {"resolved", "cancelled", "answered", "completed"}]
        events = _rows(db, "spirit_events")
        spirit_memories = _rows(db, "spirit_memories")
    briefing = source / "workspace" / "briefing"
    original = _text(briefing / "original_research_goal.md").strip() or metadata.get("research_goal", "")
    goal = metadata.get("research_goal", "").strip() or original
    instructions = {target: {"content": _text(briefing / filename),
                            "path": f"workspace/briefing/{filename}"}
                    for target, filename in (("core", "Session.md"), ("spirit", "Spirit.md"))
                    if (briefing / filename).is_file()}
    return {"source_session": source_session, "original_goal": original, "goal": goal,
            "mode": metadata.get("research_mode", "discovery"), "steps": steps, "memories": memories,
            "instructions": instructions,
            "legacy_conversation": conversations, "legacy_pending_decisions": pending,
            "legacy_metadata": metadata, "goal_versions": [original] if goal == original else [original, goal],
            "conversation": conversation(conversations, events, requests, steps),
            "spirit_memory": max(spirit_memories, key=lambda row: row["revision"]) if spirit_memories else None}


def import_v08(service, source, *, scope, workspace_root, model, command_id,
               max_steps=None, max_total_tokens=None, session_id=None, paused=False):
    if type(paused) is not bool:
        raise ValueError("paused must be a boolean")
    if not command_id or (max_steps is not None and (type(max_steps) is not int or max_steps < 1)):
        raise ValueError("Import requires a command_id and a positive or unspecified new Step budget")
    if max_total_tokens is not None and (type(max_total_tokens) is not int or max_total_tokens < 1):
        raise ValueError("Select a positive or unlimited new token budget")
    source, root = Path(source).resolve(), Path(workspace_root).resolve()
    if source == root or root.is_relative_to(source):
        raise ValueError("Import destination cannot be inside the old Session")
    request = dict(source=str(source), scope=scope, workspace_root=str(root), model=model,
                   max_steps=max_steps, max_total_tokens=max_total_tokens, session_id=session_id)
    if paused:
        request["paused"] = True
    completed = False
    with service.store.transaction(owner=("legacy_import", command_id), command_id=command_id):
        old = service.store.one("SELECT * FROM research_legacy_imports WHERE command_id=:command", {"command": command_id})
        if old and old["request"] != encode(request):
            raise ValueError("Import identity already identifies another source or destination")
        destination = old["session_id"] if old else allocate_session_id(service.store) if session_id is None else session_id
        if not old:
            validate_session_id(destination)
            if service.store.one("SELECT id FROM research_sessions WHERE id=:session", {"session": destination}):
                raise ValueError("Import destination Session already exists")
            service.db.execute("""INSERT INTO research_legacy_imports(command_id,request,session_id,state)
                VALUES(:command,:request,:session,'pending')""",
                {"command": command_id, "request": encode(request), "session": destination})
        elif old["state"] == "completed":
            completed = True
    if completed:
        with service.store.transaction(destination, command_id=command_id):
            service.db.execute("""INSERT INTO research_default_tools(session_id) VALUES(:session)
                ON CONFLICT(session_id) DO NOTHING""", {"session": destination})
        return service.snapshot(destination)
    target = root / "Sessions" / destination
    marker = target / ".aros-import.json"
    if not target.exists():
        target.parent.mkdir(parents=True, exist_ok=True)
        stage = Path(tempfile.mkdtemp(prefix=".import-" + destination + "-", dir=target.parent))
        try:
            shutil.copytree(source, stage, symlinks=True, dirs_exist_ok=True,
                            ignore=lambda directory, names: [name for name in names if Path(directory) == source and name in {"session.db", "session.db-wal", "session.db-shm"}])
            with closing(connect_sqlite(source / "session.db", readonly=True)) as original:
                with closing(connect_sqlite(stage / "session.db")) as archive:
                    original.backup(archive)
            (stage / ".aros-import.json").write_text(encode({"command_id": command_id, "source": str(source)}), encoding="utf-8")
            try:
                stage.rename(target)
            except OSError:
                if not target.exists():
                    raise
                # Another delivery may have published the same import. Its
                # durable source/command marker is checked below before use.
        finally:
            if stage.exists():
                shutil.rmtree(stage)
    if not marker.is_file() or json.loads(marker.read_text(encoding="utf-8")) != {"command_id": command_id, "source": str(source)}:
        raise ValueError("Import destination already contains unrelated files")
    imported = inspect_v08(target, source_session=source.name)
    mode = compatible_mode(imported["mode"])
    draft = not imported["original_goal"].strip()
    if draft and imported["steps"]:
        raise ValueError("An existing research history needs its original goal before continuation")
    relative = target.relative_to(root) / "workspace" if (target / "workspace").is_dir() else target.relative_to(root)
    service.create_session(imported["original_goal"], scope=scope, workspace_root=str(root), working_directory=relative.as_posix(),
        model=model, mode=mode, max_steps=max_steps, max_total_tokens=max_total_tokens, session_id=destination, draft=(draft or paused),
        command_id="import-session:" + command_id)
    title = imported["legacy_metadata"].get("session_title")
    if isinstance(title, str) and title.strip():
        service.metadata.name_initial(destination, title)
    from .instruction_access import import_guidance
    import_guidance(service, destination, imported["instructions"], command_id)
    pause_command = "import-pause:" + command_id
    with service.store.transaction(destination, command_id=command_id,
                                   owners=[("command", pause_command)] if paused or draft else ()):
        if service.store.one("SELECT state FROM research_legacy_imports WHERE command_id=:command", {"command": command_id})["state"] == "completed":
            return service.snapshot(destination)
        if imported["goal"] != imported["original_goal"]:
            service._revise_goal(service.store.require("research_sessions", destination), imported["goal"], "Imported human-aligned v08 goal", None)
        imported["origin"] = {"format": "qiushi-v08", "session_id": source.name,
                              "archive": "workspace:///" + (target.relative_to(root) / "session.db").as_posix(),
                              "mode_mapping": {"version":1,"source":imported["legacy_metadata"].get("research_mode"),"target":mode},
                              "historical_file_snapshots": False}
        service.db.execute("""INSERT INTO research_inherited_context(session_id,payload,native)
            VALUES(:session,:payload,:native)""",
            {"session": destination, "payload": encode(imported), "native": encode({"archive": imported["origin"]["archive"]})})
        service.db.execute("""INSERT INTO research_default_tools(session_id) VALUES(:session)
            ON CONFLICT(session_id) DO NOTHING""", {"session": destination})
        service.store.event(destination, "legacy_imported", imported["origin"])
        from .progress import adopt_history
        adopt_history(service, destination)
        if paused or draft:
            service.pause(destination, command_id=pause_command)
        service.db.execute("UPDATE research_legacy_imports SET state='completed' WHERE command_id=:command", {"command": command_id})
    return service.snapshot(destination)
