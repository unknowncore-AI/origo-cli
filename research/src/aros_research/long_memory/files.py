"""Editable formal files synchronized by content CAS, separate from work notes."""
from hashlib import sha256
import json
from pathlib import Path

from aros_research.client import HarnessError
from aros_research.storage.locks import operation_lock
from aros_research.ttcs._runs import Conflict, encode, transaction
from .prompts import MODULES


def digest(text):
    return sha256(text.encode("utf-8")).hexdigest()


def synchronize(gateway, path, base, current, *, adopt, acknowledge, check):
    """Three-way compare without assuming an edited file was written by a model."""
    base = dict(base) if base is not None else None
    try:
        text = gateway.read_text(path)
    except HarnessError as error:
        if error.status != 404:
            raise
        text = None
    check()
    state = current()
    if state is None:
        return {"path": path, "status": "unpublished"}
    target = digest(state["content"])
    actual = digest(text) if text is not None else None
    result = {"path": path, "ref": state["ref"]}
    if actual == target:
        same_version = base and (json.loads(base["ref"]) == state["ref"] if "ref" in base
                                 else base.get("revision") == state["ref"].get("revision"))
        if not same_version or base["sha256"] != target:
            acknowledge(state["ref"], target)
        return {**result, "status": "synced"}
    file_changed = text is not None and (not base or actual != base["sha256"])
    version_changed = not base or target != base["sha256"]
    if file_changed:
        if version_changed:
            return {**result, "status": "conflict"}
        try:
            updated = adopt(text, state["ref"])
        except Conflict:
            return {**result, "status": "conflict"}
        check()
        acknowledge(updated["ref"], actual)
        return {"path": path, "ref": updated["ref"], "status": "imported"}
    gateway.ensure_directory(path.rsplit("/", 1)[0])
    try:
        gateway.write_text(path, state["content"], expected_sha256=actual or "")
    except HarnessError as error:
        if error.status != 409:
            raise
        return {**result, "status": "conflict"}
    check()
    acknowledge(state["ref"], target)
    return {**result, "status": "published"}


def file_lock(target, session_id):
    local = target.local_path if hasattr(target, "local_path") else Path(target)
    lock = local.with_name(local.name + ".memory-files") / digest(session_id)
    return operation_lock(target, lock, "memory-files", session_id)


def sync(memory, session_id):
    gateway = memory.runs.gateway
    if not callable(getattr(gateway, "read_text", None)):
        return []
    config = memory.configuration(session_id)["config"]
    directory = config.get("memory_directory")
    if not directory:
        return []
    results = []
    with file_lock(memory.path, session_id) as check:
        bundle = memory.context(session_id)
        for module in MODULES:
            path = directory + "/Navigator/" + module + ".md"
            with transaction(memory.path) as db:
                base = db.execute("SELECT * FROM long_memory_files WHERE session_id=:session AND module=:module",
                                  {"session": session_id, "module": module}).fetchone()

            def current():
                if not bundle:
                    return None
                text = bundle.get("sparse", {}).get(module) or bundle.get("dense", {}).get(module)
                return {"ref": bundle["ref"], "content": text} if text else None

            def adopt(text, ref):
                nonlocal bundle
                result = memory.revise(session_id, expected_ref={key: ref[key] for key in ("object_id", "version_id")},
                    modules={module: text}, command_id="memory-file:" + digest(encode([session_id, module, ref, text])),
                    source={"kind": "file", "path": path})
                bundle = memory.context(session_id)
                return result

            def ack(ref, content_hash):
                with transaction(memory.path, write=True, owner=("long-memory-session", session_id)) as db:
                    db.execute("""INSERT INTO long_memory_files(session_id,module,ref,sha256)
                        VALUES(:session,:module,:ref,:sha) ON CONFLICT(session_id,module)
                        DO UPDATE SET ref=excluded.ref,sha256=excluded.sha256""",
                        {"session": session_id, "module": module, "ref": encode(ref), "sha": content_hash})

            results.append(synchronize(gateway, path, base, current, adopt=adopt, acknowledge=ack, check=check))
    return results
