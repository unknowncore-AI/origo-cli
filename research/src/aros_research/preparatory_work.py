def first_loop(service, session_id, loop_id):
    first = loop_id is not None and service.store.one(
        "SELECT id FROM research_loops WHERE id=:loop AND session_id=:session AND ordinal=1",
        {"loop": loop_id, "session": session_id}) is not None
    if not first:
        return False
    from .core.loops import _start_record
    return (_start_record(service, session_id, loop_id).get("handoff") or {}).get("disposition") != "retained_after_cancel"


def includes(service, session_id, loop_id, source_loop_id):
    return source_loop_id == loop_id or source_loop_id is None and first_loop(service, session_id, loop_id)


def loop_filter(service, session_id, loop_id, column="w.loop_id", parameter="loop"):
    if loop_id is None:
        return column + " IS NULL"
    matched = column + "=:" + parameter
    return "(" + matched + " OR " + column + " IS NULL)" if first_loop(service, session_id, loop_id) else matched
