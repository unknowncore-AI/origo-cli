"""Frozen publication intents and recovery of the catalog's actual receipt."""
import json

from ._storage import encoded, normalize_scope
from .client import UniverseConflict


def publish(knowledge, key, request, check, *, stage_id=None):
    table = "knowledge_syntheses" if stage_id is None else "knowledge_synthesis_stages"
    where = "key=:key" if stage_id is None else "task_key=:key AND stage_id=:stage"
    params = {"key": key, **({"stage": stage_id} if stage_id is not None else {})}
    row = knowledge.db.execute(f"SELECT publication_request_json FROM {table} WHERE {where}", params).fetchone()
    frozen = json.loads(row[0]) if row[0] else {
        "source_path": None, "object_id": None, "expected_version": None, **request}
    check()
    receipt = knowledge.universe.publication_receipt(frozen["command_id"], scope=frozen["scope"])
    if receipt is None:
        check()
        with knowledge.db.transaction(write=True, owner=("knowledge-synthesis", key)):
            knowledge.db.execute(f"""UPDATE {table} SET publication_request_json=COALESCE(publication_request_json,:request)
                WHERE {where}""", {**params, "request": encoded(frozen)})
            frozen = json.loads(knowledge.db.execute(
                f"SELECT publication_request_json FROM {table} WHERE {where}", params).fetchone()[0])
        check()
        receipt = knowledge.universe.publish(**frozen)
        record = json.loads(frozen["text"])
    else:
        # A pre-intent writer may have committed different serialized content.
        # The catalog receipt, not today's reconstruction, owns that version.
        if (receipt["kind"] != frozen["kind"]
                or normalize_scope(receipt["scope"]) != normalize_scope(frozen["scope"])):
            raise UniverseConflict("conflict", "Synthesis publication receipt has different ownership or object kind")
        record = json.loads(knowledge.universe.read_bytes(receipt["ref"], scope=receipt["scope"]))
    check()
    return receipt, record
