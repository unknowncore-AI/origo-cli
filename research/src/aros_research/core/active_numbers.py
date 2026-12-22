"""Short references for Main publications within one Session."""
from __future__ import annotations


def numbers(service, session_id):
    # The Session lock orders new messages. Retries, upgrades and replies
    # never create a second publication. Filtering a page cannot renumber it.
    rows = service.db.execute("""SELECT id FROM research_messages WHERE session_id=:session
        AND (kind='decision_request' OR (kind='communication' AND actor IN
             ('SessionSpirit','Agent1','Agent2','Agent3','Agent4')))
        ORDER BY seq""", {"session": session_id})
    return {row[0]: index for index, row in enumerate(rows, 1)}


def short_ref(record):
    # Existing tool schemas use string identifiers.
    return str(record.get("active_number") or record["id"])


def message_id(service, sid, ref):
    if type(ref) is int:
        ref = str(ref)
    if not isinstance(ref, str) or not ref.isdecimal():
        return ref
    for mid, number in numbers(service, sid).items():
        if str(number) == ref:
            return mid
    return None
