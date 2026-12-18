"""Compact Session identities allocated inside the caller's owner transaction."""
from datetime import datetime


ALPHABET = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"


def encode_year(year):
    value = year - 2026 + 1
    if value < 1:
        raise ValueError("Session year must be at least 2026")
    letters = []
    while value:
        value, digit = divmod(value - 1, 26)
        letters.append(chr(ord("A") + digit))
    return "".join(reversed(letters))


def encode_ordinal(value):
    digits = []
    while value:
        value, digit = divmod(value, 36)
        digits.append(ALPHABET[digit])
    return "".join(reversed(digits)).rjust(2, "0")


def _reserved(store, prefix):
    return store.all("""SELECT id FROM research_sessions WHERE id LIKE :prefix
        UNION SELECT id FROM research_deleted_objects WHERE kind='session' AND id LIKE :prefix
        UNION SELECT session_id AS id FROM research_forks WHERE session_id LIKE :prefix
        UNION SELECT session_id AS id FROM research_legacy_imports WHERE session_id LIKE :prefix""",
        {"prefix": prefix + "%"})


def allocate_session_id(store, *, current=None):
    """Reserve a daily ordinal; creation/import/fork records share this transaction.

    The SQL row lock serializes only this day's allocations, not ongoing research.
    A decimal-text counter avoids a fixed sequence width or SQL integer ceiling.
    Existing IDs are seeded once per day from SQL, never by walking user files.
    """
    if not store.db.in_transaction:
        raise RuntimeError("Session allocation requires an owner write transaction")
    current = current or datetime.now().astimezone()
    day = current.date().isoformat()
    prefix = f"S{current.month:02d}{current.day:02d}{encode_year(current.year)}"
    inserted = store.db.execute("""INSERT INTO research_session_sequences(day,next_ordinal)
        VALUES(:day,'1') ON CONFLICT(day) DO NOTHING RETURNING day""", {"day": day}).fetchone()
    row = store.db.execute("""UPDATE research_session_sequences SET next_ordinal=next_ordinal
        WHERE day=:day RETURNING next_ordinal""", {"day": day}).fetchone()
    ordinal = int(row[0])
    if inserted:
        for reserved in _reserved(store, prefix):
            suffix = reserved["id"][len(prefix):]
            if len(suffix) >= 2 and all(char in ALPHABET for char in suffix):
                ordinal = max(ordinal, int(suffix, 36) + 1)
    while True:
        candidate = prefix + encode_ordinal(ordinal)
        ordinal += 1
        if not store.one("""SELECT id FROM research_sessions WHERE id=:id
            UNION SELECT id FROM research_deleted_objects WHERE kind='session' AND id=:id
            UNION SELECT session_id FROM research_forks WHERE session_id=:id
            UNION SELECT session_id FROM research_legacy_imports WHERE session_id=:id""", {"id": candidate}):
            store.db.execute("UPDATE research_session_sequences SET next_ordinal=:next WHERE day=:day",
                             {"day": day, "next": str(ordinal)})
            return candidate
