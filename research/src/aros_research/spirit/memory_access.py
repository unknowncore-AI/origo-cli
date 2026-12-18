"""Product and worker access to the SessionSpirit working-memory owner."""
from .memory import SpiritMemory


def file_lock(service, session_id):
    from hashlib import sha256
    from ..storage.locks import operation_lock
    target = service.db.target
    lock = target.local_path.with_name(target.local_path.name + ".memory-files") / sha256(session_id.encode()).hexdigest()
    return operation_lock(target, lock, "spirit-memory-files", session_id)


def owner(application, service):
    from ..support_api import summary_counter
    from ..support_parent import children, publication
    from ..long_memory.child_view import read
    return SpiritMemory(service, application=application, token_counter=summary_counter(),
                        child_work=lambda binding, snapshot: children(application, binding, snapshot),
                        child_work_view=lambda binding: read(application, binding, research=service),
                        publication_guard=lambda session_id: publication(application, session_id))


def pending_files(service):
    from ..storage.sql import json_text
    if not callable(getattr(service.gateway, "read_text", None)):
        return []
    content = json_text(service.db.dialect, "m.content", "memory")
    return [row["session_id"] for row in service.store.all(f"""SELECT m.session_id
        FROM research_spirit_memory m
        LEFT JOIN research_spirit_memory_files f ON f.session_id=m.session_id
        WHERE m.job_id IS NOT NULL AND m.revision>COALESCE(f.revision,0)
        AND {content} IS NOT NULL
        AND NOT EXISTS(SELECT 1 FROM research_spirit_memory newer
            WHERE newer.session_id=m.session_id AND newer.revision>m.revision)
        AND NOT EXISTS(SELECT 1 FROM research_deleted_objects d
            WHERE d.kind='session' AND d.id=m.session_id AND d.deleted_at IS NOT NULL)
        AND NOT EXISTS(SELECT 1 FROM research_purge_sessions p WHERE p.session_id=m.session_id)
        ORDER BY m.session_id""")]


def sync_files(application, service, session_id):
    from hashlib import sha256
    from ..database import migrate
    from ..long_memory.files import synchronize
    from ..workspace_layout import support_directory
    from .memory import latest
    from .memory_feedback import reference

    if not callable(getattr(service.gateway, "read_text", None)):
        return []
    migrate(service.db, "research_0018")
    session = service.store.require("research_sessions", session_id)
    path = support_directory(session_id, "memory", session_root=session["session_directory"]) + "/Spirit.md"
    memory = owner(application, service)

    def current():
        saved = latest(service, session_id)
        if not saved or not saved.get("job_id") or "memory" not in saved["content"]:
            return None
        return {"ref": reference(session_id, saved["job_id"], saved["revision"]), "content": saved["content"]["memory"]}

    def adopt(text, ref):
        result = memory.revise(session_id, content=text, expected_revision=ref["revision"],
            command_id="spirit-memory-file:" + sha256((session_id + ":" + str(ref["revision"]) + ":" + text).encode()).hexdigest(),
            source={"kind": "file", "path": path})
        return {"ref": reference(session_id, result["job_id"], result["revision"])}

    def ack(ref, content_hash):
        with service.store.transaction(session_id):
            service.db.execute("""INSERT INTO research_spirit_memory_files(session_id,revision,sha256)
                VALUES(:session,:revision,:sha) ON CONFLICT(session_id) DO UPDATE
                SET revision=excluded.revision,sha256=excluded.sha256""",
                {"session": session_id, "revision": ref["revision"], "sha": content_hash})

    with file_lock(service, session_id) as check:
        from ..purge import session_selected
        if session_selected(service, session_id):
            return []
        base = service.store.one("SELECT * FROM research_spirit_memory_files WHERE session_id=:session", {"session": session_id})
        return [synchronize(service.gateway, path, base, current, adopt=adopt, acknowledge=ack, check=check)]


def dispatch(application, service, session_id, method, parts, query, payload, command_id):
    from ..api import ApiError
    service.store.require("research_sessions", session_id)
    memory = owner(application, service)
    if parts == ["revisions"] and method == "POST":
        from ..human_identity import current_user_id
        if set(payload) != {"content", "expected_revision"}:
            raise ValueError("Spirit memory revision needs content and expected_revision")
        result = memory.revise(session_id, command_id=command_id,
                               source={"kind": "human", "user_id": current_user_id()}, **payload)
        application.wake(session_id)
        return result
    if len(parts) == 3 and parts[0] == "jobs" and method == "POST":
        if memory.get(parts[1])["session_id"] != session_id:
            raise KeyError(parts[1])
        if parts[2] == "input":
            from ..human_identity import current_user_id
            if set(payload) != {"text"}:
                raise ValueError("Memory task input needs original text")
            result = memory.input(parts[1], command_id=command_id,
                                  source={"kind": "human", "user_id": current_user_id()}, **payload)
        elif parts[2] == "retry" and not payload:
            result = memory.retry(parts[1], command_id=command_id)
        else:
            raise ValueError("Select input or retry for this memory task")
        application.wake(session_id)
        return result
    if not parts:
        if method == "GET":
            return memory.view(session_id, limit=int(query.get("limit", ["50"])[0]),
                               before=query.get("before", [None])[0])
        if method == "POST":
            if set(payload) - {"force"} or type(payload.get("force", False)) is not bool:
                raise ValueError("Memory organization accepts a force boolean")
            shared = service.read_shared_context(session_id)
            result = memory.request(session_id, command_id=command_id, shared_snapshot=shared, **payload)
            application.wake(None)
            return result
    if parts == ["config"] and method == "POST":
        result = memory.configure(session_id, command_id=command_id, **payload)
        application.wake(None)
        return result
    if len(parts) == 2 and parts[0] == "jobs" and method == "GET":
        result = memory.get(parts[1], include_children=True, child_after=query.get("child_after", [None])[0],
                            child_limit=int(query.get("child_limit", ["100"])[0]))
        if result["session_id"] != session_id:
            raise KeyError(parts[1])
        return result
    if parts == ["source"] and method == "POST":
        if payload["ref"].get("session_id") != session_id:
            raise KeyError(payload["ref"].get("job_id"))
        return memory.read(**payload)
    raise ApiError(404, "not_found", "No such SessionSpirit memory endpoint")
