"""Conversation positions captured from a published output's actual input."""


def publication_anchor(service, run, snapshot, source_message_id):
    messages = snapshot.get("messages", [])
    boundary = next((index for index, message in enumerate(messages)
                     if message["message_id"] == source_message_id), None)
    if boundary is None:
        return None
    initial = snapshot.get("spec", {}).get("messages", [])
    if any(message["message_id"] == source_message_id for message in initial):
        return None
    identifiers = {message["message_id"] for message in [*initial, *messages[:boundary]]}
    if not identifiers:
        return None
    ancestors = service.store.all("""WITH RECURSIVE ancestors(id,parent_run_id) AS (
        SELECT id,parent_run_id FROM research_runs WHERE id=:run AND session_id=:session
        UNION
        SELECT r.id,r.parent_run_id FROM research_runs r JOIN ancestors a ON r.id=a.parent_run_id
        WHERE r.session_id=:session
    ) SELECT id FROM ancestors""", {"run": run["id"], "session": run["session_id"]})
    run_ids = {row["id"] for row in ancestors}
    # Live inputs retain their original Research identity before the receiving
    # Run suffix, including inputs inherited from a continued parent.
    candidates = set(identifiers)
    for identifier in identifiers:
        original, _, recipient = identifier.rpartition(":")
        if recipient in run_ids:
            candidates.add(original)
    values = {"session": run["session_id"],
              **{f"run_{index}": identifier for index, identifier in enumerate(run_ids)}}
    run_names = ",".join(":" + key for key in values if key.startswith("run_"))
    anchor = None
    ordered = sorted(candidates)
    for start in range(0, len(ordered), 400):
        ids = {f"id_{index}": identifier for index, identifier in enumerate(ordered[start:start + 400])}
        names = ",".join(":" + key for key in ids)
        row = service.store.one(f"""SELECT message_id,seq FROM (
            SELECT id AS message_id,seq FROM research_messages
            WHERE session_id=:session AND id IN ({names})
            UNION
            SELECT m.id AS message_id,m.seq FROM research_replies q
            JOIN research_messages m ON m.id=q.message_id AND m.session_id=q.session_id
            WHERE q.session_id=:session AND q.input_id IN ({names})
            UNION
            SELECT id AS message_id,seq FROM research_messages
            WHERE session_id=:session AND source_run_id IN ({run_names})
              AND source_message_id IN ({names}) AND source_tool_call_id IS NULL
        ) AS known ORDER BY seq DESC LIMIT 1""", {**values, **ids})
        if row is not None and (anchor is None or row["seq"] > anchor["seq"]):
            anchor = row
    return anchor
