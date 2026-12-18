"""Authored revisions keep original coverage and immutable model publications."""
from copy import deepcopy
import json

from aros_research.core.store import now
from aros_research.ttcs._runs import Conflict, NotReady, digest, encode, transaction
from .prompts import MODULES


def decode(row):
    if row is None:
        return None
    value = dict(row)
    for key in ("request", "modules", "bundle", "publication", "ref"):
        value[key] = json.loads(value[key]) if value[key] else None
    return value


def latest(memory, session_id):
    with transaction(memory.path) as db:
        return decode(db.execute("SELECT * FROM long_memory_revisions WHERE session_id=:session ORDER BY revision DESC LIMIT 1",
                                 {"session": session_id}).fetchone())


def read(memory, session_id, revision):
    with transaction(memory.path) as db:
        row = db.execute("SELECT * FROM long_memory_revisions WHERE session_id=:session AND revision=:revision",
                         {"session": session_id, "revision": revision}).fetchone()
    if row is None:
        raise KeyError(revision)
    return decode(row)


def view(record):
    return {"session_id": record["session_id"], "revision": record["revision"], "status": record["status"],
            "ref": record["ref"], "coverage": record["bundle"]["coverage"]}


def context(memory, state, generated):
    edited = latest(memory, state["session_id"])
    if edited and edited["status"] == "published" and edited["base_job"] == state["published_job"]:
        return {**edited["bundle"], "ref": edited["ref"]}
    return generated


def guard(memory, job, db):
    if job["kind"] == "review":
        return True
    row = db.execute("SELECT revision FROM long_memory_revisions WHERE session_id=:session ORDER BY revision DESC LIMIT 1",
                     {"session": job["session_id"]}).fetchone()
    if row and row["revision"] != job["request"]["plan"].get("authored_revision", 0):
        db.execute("UPDATE long_memory_jobs SET status='conflict',errors=:errors WHERE job_id=:job",
                   {"job": job["job_id"], "errors": encode({"publication":
                       "Formal memory changed after preparation; the candidate remains readable"})})
        db.execute("UPDATE long_memory_sessions SET active_job=NULL WHERE session_id=:session AND active_job=:job",
                   {"session": job["session_id"], "job": job["job_id"]})
        return False
    return True


def revise(memory, session_id, *, expected_ref, modules, command_id, source):
    if (not isinstance(modules, dict) or not modules or set(modules) - set(MODULES)
            or any(not isinstance(value, str) or not value.strip() for value in modules.values())):
        raise ValueError("Provide nonempty complete history, evidence or trajectory module text")
    if (not isinstance(expected_ref, dict) or set(expected_ref) != {"object_id", "version_id"}
            or any(not isinstance(value, str) or not value for value in expected_ref.values())
            or not isinstance(command_id, str) or not command_id.strip()):
        raise ValueError("The current exact publication ref and command_id are required")
    request = dict(expected_ref=expected_ref, modules=modules, source=source)
    with transaction(memory.path, write=True, owner=("long-memory-session", session_id)) as db:
        existing = decode(db.execute("SELECT * FROM long_memory_revisions WHERE session_id=:session AND command_id=:command",
                                     {"session": session_id, "command": command_id}).fetchone())
        if existing:
            if existing["request"] != request:
                raise Conflict("Memory revision command already names different content or author")
            revision = existing["revision"]
        else:
            state = memory._session(session_id)
            if not state["published_job"]:
                raise NotReady("Publish memory before editing its formal modules")
            if state["active_job"] and memory._job(state["active_job"])["status"] == "publishing":
                raise Conflict("Recover the pending publication before revising its formal memory")
            previous = latest(memory, session_id)
            if previous and previous["status"] != "published":
                raise NotReady("Recover the existing authored publication first")
            current = memory.context(session_id)
            if {key: current["ref"][key] for key in expected_ref} != expected_ref:
                raise Conflict("The selected memory publication changed")
            revision = previous["revision"] + 1 if previous else 1
            authored = {**(previous["modules"] if previous else {}), **modules}
            bundle = deepcopy(current)
            bundle.pop("ref", None)
            for module, text in modules.items():
                layer = "sparse" if bundle.get("sparse", {}).get(module) else "dense"
                bundle.setdefault(layer, {})[module] = text
            bundle["amendment"] = {"revision": revision, "previous_ref": expected_ref,
                                   "source": source, "modules": deepcopy(modules)}
            publication = {"scope": state["scope"], "kind": "history_memory",
                "title": f"{session_id} authored memory", "text": encode(bundle),
                "sources": [expected_ref], "object_id": "long-memory-authored-" + digest([state["scope"], session_id]),
                "base_version": previous["ref"]["version_id"] if previous else None,
                "operation_id": "long-memory-revise:" + digest([session_id, command_id])}
            db.execute("""INSERT INTO long_memory_revisions
                (session_id,revision,command_id,request,base_job,modules,bundle,publication,status,created_at)
                VALUES(:session,:revision,:command,:request,:job,:modules,:bundle,:publication,'publishing',:created)""",
                {"session": session_id, "revision": revision, "command": command_id, "request": encode(request),
                 "job": state["published_job"], "modules": encode(authored), "bundle": encode(bundle),
                 "publication": encode(publication), "created": now()})
    return resume(memory, session_id, revision)


def resume(memory, session_id, revision):
    record = read(memory, session_id, revision)
    if record["status"] == "published":
        return view(record)
    ref = memory.publisher.publish_text(**record["publication"])
    with transaction(memory.path, write=True, owner=("long-memory-session", session_id)) as db:
        db.execute("UPDATE long_memory_revisions SET ref=:ref,status='published' WHERE session_id=:session AND revision=:revision",
                   {"ref": encode(ref), "session": session_id, "revision": revision})
    return view(read(memory, session_id, revision))
