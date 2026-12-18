"""Paged original-source identities for products without loading trace bodies."""
import json

from aros_research.ttcs._runs import transaction
from aros_research.database import DatabaseTarget, local_path
from aros_research.storage.sql import json_text


def history_page(path, session_id, *, after=0, limit=50):
    if type(after) is not int or after < 0 or type(limit) is not int or not 1 <= limit <= 200:
        raise ValueError("Use a nonnegative history position and a limit from 1 to 200")
    empty = {"session_id": session_id, "items": [], "next_after": None, "has_more": False}
    if not (isinstance(path, DatabaseTarget) and path.storage.kind == "postgres") and not local_path(path).is_file():
        return empty
    with transaction(path) as db:
        if db.dialect == "postgresql" and db.execute("SELECT to_regclass('long_memory_sources')").fetchone()[0] is None:
            return empty
        fields = ",".join(f"{json_text(db.dialect, 'r.record', key)} AS {key}"
                          for key in ("role", "phase", "loop_id", "run_id"))
        rows = db.execute(f"""SELECT s.position,r.ref,r.coverage,{fields}
            FROM long_memory_sources s JOIN long_memory_raw r USING(version_id)
            WHERE s.session_id=:session AND s.position>:after ORDER BY s.position LIMIT :limit""",
            {"session": session_id, "after": after, "limit": limit + 1}).fetchall()
    items = [{**dict(row), "ref": json.loads(row["ref"]), "coverage": json.loads(row["coverage"])}
             for row in rows[:limit]]
    more = len(rows) > limit
    return {**empty, "items": items, "next_after": items[-1]["position"] if more else None, "has_more": more}
