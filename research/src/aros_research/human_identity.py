"""Authenticated human attribution propagated within one local API request."""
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
