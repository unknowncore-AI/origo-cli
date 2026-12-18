"""Inventory and capture receipts within one immutable collection import."""
import json

from ._storage import encoded
from ..storage.sql import json_int


class CapturedMembers:
    def __init__(self, acquirer, key, ordinal, progress, check):
        self.acquirer, self.key, self.ordinal, self.check = acquirer, key, ordinal, check
        frozen = progress["collection"]
        if frozen.get("format") == 3:
            return
        entries = frozen["entries"]
        converted = {**progress, "collection": {
            **{name: value for name, value in frozen.items() if name != "entries"},
            "format": 3, "entry_count": len(entries)}}
        # The same transaction transfers old active inventories and their marker.
        # Original member ordinals, captured bytes and publication intents remain.
        check()
        with acquirer._db(write=True, owner=("knowledge-item", f"{key}:{ordinal}")) as db:
            for start in range(0, len(entries), 200):
                rows = [{"key": key, "ordinal": ordinal, "member": number,
                    "entry": encoded({name: value for name, value in entry.items() if name not in {"capture", "record"}}),
                    "capture": encoded(entry["capture"]) if "capture" in entry else None,
                    "record": encoded(entry["record"]) if "record" in entry else None}
                    for number, entry in enumerate(entries[start:start + 200], start)]
                db.executemany("""INSERT INTO knowledge_collection_captures
                    (task_key,item_ordinal,member_ordinal,entry_json,capture_json,record_json)
                    VALUES(:key,:ordinal,:member,:entry,:capture,:record)
                    ON CONFLICT(task_key,item_ordinal,member_ordinal) DO UPDATE SET
                    entry_json=excluded.entry_json,
                    capture_json=COALESCE(knowledge_collection_captures.capture_json,excluded.capture_json),
                    record_json=COALESCE(knowledge_collection_captures.record_json,excluded.record_json)""", rows)
            db.execute("""UPDATE knowledge_acquisition_items SET progress_json=:progress
                WHERE task_key=:key AND ordinal=:ordinal""",
                {"key": key, "ordinal": ordinal, "progress": encoded(converted)})
        progress.clear()
        progress.update(converted)

    def last(self, field):
        column = {"capture": "capture_json", "record": "record_json"}[field]
        with self.acquirer._db() as db:
            row = db.execute(f"""SELECT MAX(member_ordinal) FROM knowledge_collection_captures
                WHERE task_key=:key AND item_ordinal=:ordinal AND {column} IS NOT NULL""",
                {"key": self.key, "ordinal": self.ordinal}).fetchone()
        return row[0] if row[0] is not None else -1

    def rows(self, *, after=-1):
        while True:
            with self.acquirer._db() as db:
                rows = db.execute("""SELECT member_ordinal,entry_json,capture_json,record_json
                    FROM knowledge_collection_captures
                    WHERE task_key=:key AND item_ordinal=:ordinal
                      AND member_ordinal>:after ORDER BY member_ordinal LIMIT 200""",
                    {"key": self.key, "ordinal": self.ordinal, "after": after}).fetchall()
            if not rows:
                return
            yield from rows
            after = rows[-1]["member_ordinal"]

    def entries(self):
        for row in self.rows():
            yield row["member_ordinal"], json.loads(row["entry_json"])

    def files(self, *, after=-1):
        for row in self.rows(after=after):
            entry = json.loads(row["entry_json"])
            if entry["kind"] == "file":
                yield (row["member_ordinal"], entry,
                       json.loads(row["capture_json"]) if row["capture_json"] else None,
                       json.loads(row["record_json"]) if row["record_json"] else None)

    def captured_bytes(self):
        with self.acquirer._db() as db:
            size = json_int(db.dialect, "capture_json", "size_bytes")
            return db.execute(f"""SELECT COALESCE(SUM({size}),0) FROM knowledge_collection_captures
                WHERE task_key=:key AND item_ordinal=:ordinal AND capture_json IS NOT NULL""",
                {"key": self.key, "ordinal": self.ordinal}).fetchone()[0]

    def save(self, number, *, capture=None, record=None):
        field, value = ("capture_json", capture) if capture is not None else ("record_json", record)
        self.check()
        with self.acquirer._db(write=True, owner=("knowledge-item", f"{self.key}:{self.ordinal}")) as db:
            db.execute(f"""INSERT INTO knowledge_collection_captures
                (task_key,item_ordinal,member_ordinal,{field}) VALUES(:key,:ordinal,:member,:value)
                ON CONFLICT(task_key,item_ordinal,member_ordinal) DO UPDATE SET {field}=excluded.{field}""",
                {"key": self.key, "ordinal": self.ordinal, "member": number, "value": encoded(value)})
