"""Narrow ResearchApplication adapter; ownership comes from the bound account."""
from .service import for_application


def dispatch(app, method, parts, query, payload):
    from ..api import ApiError
    if not (app.user_id or getattr(app, "personal_user_id", None)):
        raise ApiError(403, "account_required", "Configure the personal operator identity or use an account server")
    with app.service() as service:
        owner = for_application(app, service)
        if parts == ["notifications"] and method == "GET":
            # This SQL-only bounded catch-up keeps the inbox useful even when
            # the background worker is between wakeups. It never sends mail.
            unread = query.get("unread", ["false"])[0]
            if unread not in {"true", "false"}:
                raise ValueError("unread must be true or false")
            owner.project()
            return owner.list(before=int(query["before"][0]) if "before" in query else None,
                limit=int(query.get("limit", ["50"])[0]), unread=unread == "true")
        if len(parts) == 3 and parts[0] == "notifications":
            if parts[2] == "read" and method == "POST":
                if payload:
                    raise ValueError("Marking a notification read accepts an empty object")
                return owner.mark_read(parts[1])
            if parts[2] == "deliveries" and method == "GET":
                return owner.deliveries(parts[1])
        if parts == ["notification-channels"] and method == "GET":
            return owner.channels()
        if len(parts) == 2 and parts[0] == "notification-channels" and method == "PUT":
            result = owner.save_channel(parts[1], **payload)
            app.wake(None)
            return result
        if len(parts) == 3 and parts[0] == "notification-deliveries" and parts[2] == "retry" and method == "POST":
            if set(payload) - {"allow_uncertain"} or type(payload.get("allow_uncertain", False)) is not bool:
                raise ValueError("Delivery retry accepts allow_uncertain boolean")
            result = owner.retry(parts[1], **payload)
            app.wake(None)
            return result
    raise ApiError(404, "not_found", "No such notification endpoint")
