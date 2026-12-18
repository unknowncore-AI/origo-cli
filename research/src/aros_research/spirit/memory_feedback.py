"""Append published-memory references to existing SessionSpirit Runs."""
import json
from copy import deepcopy

from aros_research.context.compiler import text_message
from aros_research.core.store import encode, identity
from aros_research.source_tools import arguments as read_arguments, name as reader_name

from .memory import SCHEMA, SOURCE_KIND, latest, published_context


def reference(session_id, job_id, revision):
    return {"kind": SOURCE_KIND, "session_id": session_id, "job_id": job_id,
            "view": "memory", "revision": revision}


def context_view(memory, *, tools=None):
    """Publish the narrative and its read addresses, not the coverage ledger."""
    view = {"content": deepcopy(memory.get("content", {}))}
    selected = published_context(memory)
    if selected:
        source = (selected["source_cut"] or {}).get("ref")
        if source:
            view["sources"] = read_arguments({"action": "read", "ref": source}, tools)
        if memory.get("job_id"):
            view["read"] = read_arguments({"action": "read", "ref": reference(
                memory["session_id"], memory["job_id"], memory["revision"])}, tools)
    return view


def notice(message_id, session_id, job_id, revision, through_event, *, source=None, tools=None):
    notice = {"read": {"action": "read", "ref": reference(session_id, job_id, revision)},
              "sources": {"action": "read", "ref": {
                  "kind": SOURCE_KIND, "session_id": session_id, "job_id": job_id, "view": "sources"}}}
    if source:
        notice["source"] = source
        notice["changes"] = {"action": "read", "ref": {
            **reference(session_id, job_id, revision), "view": "changes"}}
    for key in ("read", "sources", "changes"):
        if key in notice:
            notice[key] = read_arguments(notice[key], tools)
    return text_message(message_id, "user",
        f"Working memory was updated. Read it with {reader_name(tools)} when relevant to the current task; "
        "sources expands the original records. This notice does not change the goal or request a reply.\n"
        + encode(notice))


def append_current(service, session_id, messages, *, tools=None):
    """A native successor bypasses compilation, but still adopts new memory."""
    memory = latest(service, session_id)
    selected = published_context(memory)
    if not selected or not memory.get("job_id"):
        return None
    revision = memory["revision"]
    prefixes = tuple(f"spirit-memory-{kind}:{session_id}:{revision}:" for kind in ("input", "context"))
    for message in messages:
        if message["message_id"].startswith(prefixes) or message["message_id"] == "context-spirit":
            # The compiler's explicit published version is already visible.
            # A legacy free-form response is not evidence of this coverage.
            try:
                value = json.loads(message["content"][0]["text"].split("\n", 1)[-1])
            except (KeyError, IndexError, ValueError):
                continue
            if isinstance(value, dict):
                ref = value.get("read", {}).get("ref", {})
                if ((ref == reference(session_id, memory["job_id"], revision)
                        and value.get("content") == memory["content"])
                        or (value.get("schema") == SCHEMA and value.get("session_id") == session_id
                            and value.get("revision") == revision)):
                    return selected
    messages.append(text_message(f"spirit-memory-context:{session_id}:{revision}:{identity('notice')}", "user",
        "Current working memory for this continuation. Original records remain available through sources:\n"
        + encode(context_view(memory, tools=tools))))
    return selected


def publish(service, session_id, job_id, revision, through_event):
    """Called in the publication transaction; no model/Host I/O or new Run."""
    from aros_research.trace_files import enqueue_memory

    enqueue_memory(service, session_id, revision)
    session = service.store.require("research_sessions", session_id)
    if session["cancelled"]:
        return
    # Native branches retain their frozen Main prefix and task. New Main Runs
    # adopt memory through compilation or append_current for native successors.
    source = latest(service, session_id)["content"].get("source")
    consumers = "kind IN ('core','spirit','dialogue')" if source else "actor='SessionSpirit' AND kind='spirit'"
    for run in service.store.all(f"""SELECT id FROM research_runs WHERE session_id=:session
            AND {consumers} AND consumed=0
            AND status IN ('pending_create','ready','running','waiting','paused')""", {"session": session_id}):
        command_id = f"spirit-memory-input:{session_id}:{revision}:{run['id']}"
        spec = service.store.one("SELECT spec FROM research_runs WHERE id=:id", {"id": run["id"]})
        message = notice(command_id, session_id, job_id, revision, through_event, source=source,
                         tools=json.loads(spec["spec"]).get("tools"))
        service.store.enqueue(session_id, run["id"], "input", message, command_id)
