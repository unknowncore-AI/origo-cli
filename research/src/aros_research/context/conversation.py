"""Select original dialogue not yet represented by published working memory."""

from aros_research.human_identity import attributed


def authored_goal_revision(session, conversation):
    source = session.get("goal_source") or {}
    if source.get("actor") != "SessionSpirit":
        return None
    return next((row for row in conversation if row["id"] == source.get("source_message_id")
                 and row["actor"] == "SessionSpirit" and row["kind"] == "goal_revision"
                 and row["content"] == [{"type": "text", "text": session["goal"]}]), None)


def select_conversation(session, actor, published=None):
    rows = [attributed(row) for row in session["conversation"] if row.get("recipient") in (None, actor)]
    latest = next((row["id"] for row in reversed(rows) if row["actor"] == "human"), None)
    pending = set(session.get("pending_human_message_ids", []))
    through = (published.get("source_cut") or {}).get("through_message", 0) if published else 0
    # A published narrative covers earlier dialogue, not its reply/control state.
    # Keep the latest addressed human words verbatim even when already covered.
    return [row for row in rows if row["id"] == latest or row["id"] in pending or not through
            or row.get("seq", through + 1) > through]
