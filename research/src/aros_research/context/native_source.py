"""Expand exact native observations through Knowledge without another archive."""
from copy import deepcopy
from contextlib import closing
import json

from aros_research.core.run_identity import registered, same_owner
from aros_research.core.store import encode
from aros_research.database import connect
from aros_research.spirit.observations import project


KIND = "native_observation"
FIELDS = ("run_id", "revision", "message_id", "snapshot_id", "continuation_job_id", "content_index")


def reference(source):
    return {"kind": KIND, **{key: source[key] for key in FIELDS if key in source}}


def inherited_steps(service, context):
    """Resolve only the ancestor Steps frozen by the existing fork manifest.

    Each ancestor has its own committed boundary. Native reads below that cut
    use saved captures, never the ancestor's mutable Run tail.
    """
    if not context:
        return []
    from .history_selection import history_step_is_complete
    records, boundaries = [], {}
    for step in context.get("steps", []):
        if not history_step_is_complete(step):
            continue
        source = step.get("source", {})
        session_id = source.get("session_id") or step.get("source_session_id") or context["origin"]["session_id"]
        records.append((session_id, step))
        if session_id not in boundaries or step["ordinal"] > boundaries[session_id]["ordinal"]:
            boundaries[session_id] = step
    cuts = {}
    for session_id, boundary in boundaries.items():
        saved = service.store.one("""SELECT committed_at FROM research_steps
            WHERE id=:step AND session_id=:session AND ordinal=:ordinal AND status='committed'""",
            {"step": boundary["id"], "session": session_id, "ordinal": boundary["ordinal"]})
        if saved and saved["committed_at"]:
            cuts[session_id] = saved["committed_at"]
    return [(session_id, step, cuts[session_id]) for session_id, step in records if session_id in cuts]


def _continuation_snapshots(service, session_id, run_id, *, revision=None, job_id=None, through=None, observer=None):
    if observer:
        # Observer continuations are private to that Run and have no entry in
        # the main Session's context requests.
        owners = {job_id}
    else:
        owners = {row["id"] for row in service.store.all("""SELECT id FROM research_context_requests
            WHERE session_id=:session AND run_id=:run AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut)""",
            {"session": session_id, "run": run_id, "cut": through})}
    if not owners or (job_id is not None and job_id not in owners):
        return []
    # ResearchApplication uses sibling domain targets with the same storage
    # owner. Do not instantiate ContinuationService: reads must not migrate it.
    research_target = service.db.target
    target = research_target.storage.target(research_target.local_path.with_name("continuation.sqlite"), "continuation")
    if target.storage.kind == "sqlite" and not target.local_path.is_file():
        return []
    with closing(connect(target)) as db:
        present = (db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='continuation_jobs'").fetchone()
                   if db.dialect == "sqlite" else db.execute("SELECT to_regclass('continuation_jobs')").fetchone()[0])
        if not present:
            return []
        selected = [job_id] if job_id is not None else sorted(owners)
        result = []
        for offset in range(0, len(selected), 200):
            values = {f"job{i}": value for i, value in enumerate(selected[offset:offset + 200])}
            names = ",".join(":" + key for key in values)
            for row in db.execute(f"SELECT job_id,record,rowid FROM continuation_jobs "
                                  f"WHERE run_id=:run AND job_id IN ({names})", {**values, "run": run_id}):
                snapshot = json.loads(row["record"]).get("snapshot")
                if not snapshot or (revision is not None and snapshot.get("revision") != revision):
                    continue
                spec = snapshot.get("spec", {})
                if observer and not same_owner(spec, observer):
                    continue
                if spec.get("run_id") == run_id and spec.get("domain", {}).get("session_id") == session_id:
                    result.append((row["rowid"], {"continuation_job_id": row["job_id"]}, snapshot))
        return [(origin, snapshot) for _, origin, snapshot in
                sorted(result, key=lambda item: (item[2]["revision"], item[0]))]


def snapshots(service, run, session_id, *, through=None):
    """Reuse native captures and the organizer's original cut, in revision order."""
    saved = {}
    for origin, snapshot in _continuation_snapshots(service, session_id, run["id"], through=through):
        if snapshot["revision"] <= run["revision"]:
            saved.setdefault(snapshot["revision"], (origin, snapshot))
    for row in service.store.all("""SELECT id,revision,snapshot FROM research_native_snapshots
            WHERE session_id=:session AND run_id=:run AND revision<=:revision
                AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut) ORDER BY revision""",
            {"session": session_id, "run": run["id"], "revision": run["revision"], "cut": through}):
        saved.setdefault(row["revision"], ({"snapshot_id": row["id"]}, json.loads(row["snapshot"])))
    if through is None and run["snapshot"]:
        latest = json.loads(run["snapshot"])
        saved.setdefault(latest["revision"], ({}, latest))
    return [saved[revision] for revision in sorted(saved)]


def _organizer_source(service, ref, caller):
    index = ref.get("source_index")
    owner = caller.get("domain", {}).get("id", "")
    if (set(ref) - {"kind", "source_index", "content_index"} or type(index) is not int or index < 1
            or not owner.startswith("continuation:")):
        raise ValueError("Use the source_index supplied by this context organizer")
    target = service.db.target
    target = target.storage.target(target.local_path.with_name("continuation.sqlite"), "continuation")
    if target.storage.kind == "sqlite" and not target.local_path.is_file():
        raise KeyError("The context organizer source is unavailable")
    with closing(connect(target)) as db:
        row = db.execute("SELECT record FROM continuation_jobs "
                         "WHERE job_id=:job AND EXISTS(SELECT 1 FROM auxiliary_runs "
                         "WHERE owner=:owner AND run_id=:run)",
                         {"job": owner.removeprefix("continuation:"),
                          "owner": owner, "run": caller["run_id"]}).fetchone()
    if row is None:
        raise KeyError("The context organizer source is unavailable")
    snapshot = json.loads(row["record"])["snapshot"]
    messages, spec = snapshot["messages"], snapshot["spec"]
    if index > len(messages):
        raise KeyError("The context organizer source is unavailable")
    if (spec["scope"] != caller["scope"] or spec.get("domain", {}).get("session_id") != caller.get("domain", {}).get("session_id")):
        raise KeyError("The context organizer source belongs to a different research space")
    return spec, messages[index - 1], snapshot["revision"]


def _image(ref, spec, message):
    index = ref.get("content_index")
    if type(index) is not int or not 0 <= index < len(message.get("content", [])):
        raise ValueError("Select one saved image with content_index")
    block = message["content"][index]
    if block.get("type") != "image":
        raise ValueError("The selected content block is not an Image")
    return {"ref": deepcopy(ref), "working_directory": spec.get("working_directory", "."),
            "content": [deepcopy(block)]}


def _page(ref, spec, message, offset, limit):
    text = encode(message)
    end = min(len(text), offset + limit)
    return {"ref": deepcopy(ref), "media_type": "application/json",
            "working_directory": spec.get("working_directory", "."),
            "text": text[offset:end], "offset": offset, "offset_unit": "characters",
            "next_offset": end if end < len(text) else None, "total_characters": len(text)}


def read_source(service, ref, *, caller, offset=0, limit=65536, original=False, include_runtime=True):
    """Read one projected original, using the same character pages as Spirit sources.

    The adapter supplies the native caller spec. A Session's registered old Run
    retains access after a project move. Forks can read ancestor evidence within
    their saved Step boundary, not later work or unmerged branches. No gateway
    refresh, snapshot creation, or latest-version alias. original=True returns
    one explicitly selected saved Image block, not the current workspace file.
    """
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 1048576:
        raise ValueError("Use a nonnegative character offset and a read size from 1 to 1048576")
    if ref.get("kind") == KIND and "source_index" in ref:
        spec, saved, revision = _organizer_source(service, ref, caller)
        if original:
            return _image(ref, spec, saved)
        from aros_research.spirit.observations import model_messages
        message = model_messages({"run_id": spec["run_id"], "revision": revision,
                                  "messages": [saved]}, read_refs=[ref], include_runtime=include_runtime)[0]
        if "content_index" in ref:
            index = ref["content_index"]
            if type(index) is not int or not 0 <= index < len(saved.get("content", [])):
                raise KeyError(index)
            message["content"] = [message["content"][index]]
        return _page(ref, spec, message, offset, limit)
    directory = "continuation_job_id" in ref and "message_id" not in ref
    if (ref.get("kind") != KIND or set(ref) - {"kind", *FIELDS}
            or not isinstance(ref.get("run_id"), str) or not ref["run_id"]
            or (directory and (original or "content_index" in ref))
            or (not directory and (not isinstance(ref.get("message_id"), str) or not ref["message_id"]))
            or type(ref.get("revision")) is not int or ref["revision"] < 0
            or any(key in ref and (not isinstance(ref[key], str) or not ref[key])
                   for key in ("snapshot_id", "continuation_job_id"))
            or {"snapshot_id", "continuation_job_id"} <= set(ref)):
        raise ValueError("Select run_id, revision, message_id and optionally one snapshot_id or continuation_job_id")
    missing = KeyError(f"Native observation unavailable: {ref['run_id']} revision {ref['revision']} message {ref.get('message_id', '')}")
    run = service.store.one("SELECT session_id,step_id,kind FROM research_runs WHERE id=:run", {"run": ref["run_id"]})
    session_id = caller.get("domain", {}).get("session_id")
    if not session_id:
        raise missing
    observer = None
    if run is None:
        if (caller["domain"].get("kind") != "observer" or caller.get("run_id") != ref["run_id"]
                or "continuation_job_id" not in ref or not registered(service, session_id, caller)):
            raise missing
        observer = caller
        run = {"session_id": session_id}
    current = json.loads(service.store.require("research_sessions", session_id)["scope"])
    scope = caller["scope"]
    if (any(scope.get(key) != current.get(key) for key in ("user_id", "workspace_id"))
            or (scope != current and not registered(service, session_id, caller))):
        raise missing

    through = None
    if run["session_id"] != session_id:
        inherited = service.store.one("SELECT payload FROM research_inherited_context WHERE session_id=:session",
                                      {"session": session_id})
        if inherited and run["kind"] in {"core", "spirit"}:
            through = next((cut for owner, step, cut in inherited_steps(service, json.loads(inherited["payload"]))
                            if owner == run["session_id"] and step["id"] == run["step_id"]), None)
        if through is None:
            raise missing
    source_session = run["session_id"]
    values = {"run": ref["run_id"], "revision": ref["revision"], "session": source_session, "cut": through}
    origin, snapshot = {}, None
    if "snapshot_id" in ref:
        saved = service.store.one("""SELECT id,snapshot FROM research_native_snapshots
            WHERE id=:snapshot AND run_id=:run AND revision=:revision AND session_id=:session
                AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut)""",
            {**values, "snapshot": ref["snapshot_id"]})
    elif "continuation_job_id" in ref:
        saved = None
        origin, snapshot = next(iter(_continuation_snapshots(service, source_session, ref["run_id"],
            revision=ref["revision"], job_id=ref["continuation_job_id"], through=through,
            observer=observer)), ({}, None))
    else:
        saved = service.store.one("""SELECT id,snapshot FROM research_native_snapshots
            WHERE run_id=:run AND revision=:revision AND session_id=:session
                AND (CAST(:cut AS TEXT) IS NULL OR created_at<=:cut)""", values)
        if saved is None:
            origin, snapshot = next(iter(_continuation_snapshots(service, source_session, ref["run_id"],
                revision=ref["revision"], through=through)), ({}, None))
        if saved is None and snapshot is None and through is None:
            saved = service.store.one("""SELECT snapshot FROM research_runs
                WHERE id=:run AND revision=:revision AND session_id=:session AND snapshot IS NOT NULL""", values)
    if saved is not None:
        snapshot = json.loads(saved["snapshot"])
        if "id" in saved:
            origin = {"snapshot_id": saved["id"]}
    if snapshot is None:
        raise missing
    spec = snapshot.get("spec", {})
    if (snapshot.get("revision") != ref["revision"] or spec.get("run_id") != ref["run_id"]
            or spec.get("domain", {}).get("session_id") != source_session
            or any(spec.get("scope", {}).get(key) != current.get(key) for key in ("user_id", "workspace_id"))):
        raise missing
    if directory:
        entries = [{"message_id": item["message_id"], "role": item["role"],
                    **({"tools": [call["name"] for call in item["tool_calls"]]} if item.get("tool_calls") else {})}
                   for item in snapshot["messages"]]
        return _page(ref, spec, {"messages": entries}, offset, limit)
    messages = [message for message in snapshot.get("messages", []) if message["message_id"] == ref["message_id"]]
    if len(messages) != 1:
        raise missing
    resolved = reference({**ref, **origin})
    if original:
        return _image(resolved, spec, messages[0])
    message = project({"run_id": ref["run_id"], "revision": ref["revision"], "messages": messages},
                      include_runtime=include_runtime)["messages"][0]
    for block in message.get("content", []):
        if block.get("type") == "source_reference":
            block["native_ref"].update(origin)
    if "content_index" in ref:
        index = ref["content_index"]
        if type(index) is not int or not 0 <= index < len(message.get("content", [])):
            raise KeyError(index)
        message["content"] = [message["content"][index]]
    return _page(resolved, spec, message, offset, limit)
