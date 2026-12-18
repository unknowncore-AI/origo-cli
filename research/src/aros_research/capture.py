"""Incremental publication receipts for committed Steps; research never waits."""
from dataclasses import asdict
import json

from .storage.sql import json_text
from .database import migrate
from .views import decode
from .dialogue_capture import pending_dialogue_sessions, publish_dialogue


def pending_sessions(service):
    return [row[0] for row in service.db.execute("""SELECT DISTINCT t.session_id
        FROM research_steps t LEFT JOIN research_memory_publications p ON p.step_id=t.id
        WHERE t.status='committed' AND p.step_id IS NULL""")]


def publish_committed(service, session_id, memory):
    from .purge import session_selected
    steps = service.store.all("""SELECT t.* FROM research_steps t
        LEFT JOIN research_memory_publications p ON p.step_id=t.id
        WHERE t.session_id=:session AND t.status='committed' AND p.step_id IS NULL
        ORDER BY t.ordinal LIMIT 32""", {"session": session_id})
    for row in steps:
        with service.db.transaction():
            if session_selected(service, session_id):
                return
            session = decode(service.store.require("research_sessions", session_id), "scope")
            step = decode(row, "meta_trace", "artifacts", "checkpoint")
            revision = step["checkpoint"]["goal_revision"]
            goal = service.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                                     {"session": session_id, "revision": revision})
            loop = service.store.require("research_loops", step["loop_id"])
            runs = [decode(run, "spec", "snapshot", "usage") for run in service.store.all(
                "SELECT * FROM research_runs WHERE step_id=:step AND kind!='auxiliary' ORDER BY created_at,id", {"step": step["id"]})]
            saved_step = json_text(service.db.dialect, "data", "step_id")
            cursor = service.db.execute(f"""SELECT COALESCE(MAX(seq),0) FROM research_events
                WHERE session_id=:session AND kind='step_committed' AND {saved_step}=:step""",
                {"session": session_id, "step": step["id"]}).fetchone()[0]
            source = {"id": session_id, "scope": session["scope"], "original_goal": session["original_goal"],
                      "goal": goal["goal"], "goal_revision": revision, "mode": step["checkpoint"].get("mode", loop["mode"]),
                      "steps": [step], "runs": runs, "last_event_seq": cursor}
        cut = memory.capture_step(source, step)
        # Publication has its own idempotent command. No SQL write lock crosses
        # Universe I/O; a restart recovers the same immutable publication.
        with service.store.transaction(session_id):
            if session_selected(service, session_id):
                return
            service.db.execute("""INSERT INTO research_memory_publications(step_id,session_id,source_cut,dreaming_registered)
                VALUES(:step,:session,:cut,1) ON CONFLICT(step_id) DO NOTHING""",
                {"step": step["id"], "session": session_id, "cut": json.dumps(asdict(cut), ensure_ascii=False)})


def sources(service, session_id):
    service.store.require("research_sessions", session_id)
    migrate(service.db, "research_0005")
    cuts = [json.loads(row[0]) for row in service.db.execute("""SELECT source_cut
        FROM research_memory_publications WHERE session_id=:session
        UNION ALL SELECT source_cut FROM research_dialogue_captures
        WHERE session_id=:session AND source_cut IS NOT NULL""", {"session": session_id})]
    return sorted(cuts, key=lambda cut: (cut["through_event"], cut["through_step"], cut["source_id"]))


def pending_backfill(service):
    return service.store.one("""SELECT step_id FROM research_memory_publications
        WHERE dreaming_registered=0 LIMIT 1""") is not None


def backfill_sources(service, dreaming):
    from .dreaming import SourceCut
    rows = service.store.all("""SELECT p.step_id,p.source_cut,s.scope FROM research_memory_publications p
        JOIN research_sessions s ON s.id=p.session_id WHERE p.dreaming_registered=0
        ORDER BY p.rowid LIMIT 32""")
    for row in rows:
        cut = SourceCut(**json.loads(row["source_cut"]))
        scope = cut.refs[0].get("scope", json.loads(row["scope"]))
        dreaming.record_sources(scope, [cut])
        with service.store.transaction(owner=("capture-publication", row["step_id"])):
            service.db.execute("""UPDATE research_memory_publications SET dreaming_registered=1
                WHERE step_id=:step""", {"step": row["step_id"]})
