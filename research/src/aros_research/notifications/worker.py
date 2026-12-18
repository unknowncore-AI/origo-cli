"""Attach to the existing ResearchWorker; delivery does not use a model Run."""
from .service import for_application


def pending(app):
    if not (app.user_id or getattr(app, "personal_user_id", None)):
        return
    with app.service() as service:
        owner = for_application(app, service)
        if owner.pending_sessions(limit=1):
            yield ("notification_projection", owner.user_id)
        yield from (("notification_delivery", ident) for ident in owner.pending_ids())


def advance(app, kind, ident):
    if not (app.user_id or getattr(app, "personal_user_id", None)):
        return
    with app.service() as service:
        owner = for_application(app, service)
        if kind == "notification_projection":
            if ident != owner.user_id:
                raise ValueError("Notification projection account does not match the worker")
            owner.project()
        elif kind == "notification_delivery":
            owner.deliver_one(ident)
        else:
            raise ValueError("Unknown notification work kind")
