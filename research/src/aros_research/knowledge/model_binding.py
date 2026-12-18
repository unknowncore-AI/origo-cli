from ..database import connect, migrate
from ..storage.heads import HEADS
from ..storage.sql import json_text


def bind_pending(state_path, session_id, cursor):
    db = connect(state_path)
    try:
        migrate(db, HEADS["knowledge"])
        session = json_text(db.dialect, "request_json", "spec", "domain", "session_id")
        with db.transaction(write=True, owner=("knowledge-models", session_id)):
            for table in ("knowledge_overviews", "knowledge_syntheses"):
                db.execute(f"""UPDATE {table} SET model_event_cursor=:cursor
                    WHERE model_event_cursor IS NULL AND status IN ('pending','running','waiting','paused')
                    AND {session}=:session""", {"session": session_id, "cursor": cursor})
    finally:
        db.close()
