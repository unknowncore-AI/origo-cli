"""Original human inputs at a native Main continuation boundary."""
import json

from aros_research.context.compiler import conversation_message
from aros_research.ttcs._runs import digest


def organized_inputs(service, source_run_id, messages):
    """Source identities represented by adopted memory in this native prefix."""
    present = {message["message_id"] for message in messages if message["role"] == "user"}
    if not any(identifier.startswith("continuation-memory-") for identifier in present):
        return set()
    rows = service.store.all("""WITH RECURSIVE ancestors(id,parent_run_id,session_id) AS (
        SELECT id,parent_run_id,session_id FROM research_runs WHERE id=:source
        UNION
        SELECT r.id,r.parent_run_id,r.session_id FROM research_runs r JOIN ancestors a ON r.id=a.parent_run_id
        WHERE r.session_id=a.session_id
    ) SELECT q.id,q.job FROM research_context_requests q JOIN ancestors a ON q.run_id=a.id
      WHERE q.session_id=a.session_id AND q.job IS NOT NULL""", {"source": source_run_id})
    covered = set()
    for row in rows:
        job = json.loads(row["job"])
        if job.get("status") != "applied":
            continue
        saved = job["memory"]
        # The organizer's existing content identity proves which adopted memory
        # is retained here; later or unapplied ancestor cuts do not cover input.
        if "continuation-memory-" + digest([row["id"], saved]) in present:
            covered.update(item["message_id"] for source in saved["covered_sources"] for item in source["messages"])
    return covered


def append_human_inputs(service, session, source_run_id, messages, *, actor, organized=None):
    """Keep the closed prefix; recover missing originals without tool replay."""
    source = service.store.one("SELECT spec FROM research_runs WHERE id=:id", {"id": source_run_id})
    source_tools = json.loads(source["spec"]).get("tools") or []
    present = {message["message_id"] for message in messages if message["role"] == "user"}
    present |= organized_inputs(service, source_run_id, messages) if organized is None else organized
    # Only IDs from the actual ancestor chain establish live-delivery coverage.
    # No native bodies or unrelated Session histories are loaded here.
    bindings = service.store.all("""WITH RECURSIVE ancestors(id,parent_run_id) AS (
        SELECT id,parent_run_id FROM research_runs WHERE id=:source AND session_id=:session
        UNION
        SELECT r.id,r.parent_run_id FROM research_runs r JOIN ancestors a ON r.id=a.parent_run_id
        WHERE r.session_id=:session
    ) SELECT a.id,q.message_id,q.input_id FROM ancestors a
      LEFT JOIN research_replies q ON q.run_id=a.id AND q.session_id=:session""",
        {"source": source_run_id, "session": session["id"]})
    ancestors = {row["id"] for row in bindings}
    covered = present | {row["message_id"] for row in bindings if row["input_id"] in present}
    for identifier in present:
        source_id, _, run_id = identifier.rpartition(":")
        if run_id in ancestors:
            covered.add(source_id)
    from aros_research.context.conversation import select_conversation
    from .memory import published_context
    memory = session.get("spirit_memory")
    for row in select_conversation(session, actor, published_context(memory)):
        if row["actor"] != "human" or row.get("recipient") not in (None, actor) or row["id"] in covered:
            continue
        messages.append(conversation_message(row, tools=source_tools))
        covered.add(row["id"])
