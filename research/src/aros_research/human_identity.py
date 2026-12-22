"""Human identity on incoming requests and retained Session messages."""
from contextlib import contextmanager
from contextvars import ContextVar

_user = ContextVar("research_human_user_id", default=None)


def current_user_id():
    return _user.get()


@contextmanager
def human_request(user_id):
    token = _user.set(user_id)
    try:
        yield
    finally:
        _user.reset(token)


def message_author(row):
    # Earlier mode changes saved a generated notice with the operator's identity.
    return "runtime" if row.get("kind") == "mode_revision" else row["actor"]


def attributed(row):
    actor = message_author(row)
    return row if actor == row["actor"] else {**row, "actor": actor, "human_user_id": None}
