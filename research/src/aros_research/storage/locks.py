"""Coordinate object-level I/O without keeping a SQL transaction open."""
from contextlib import closing, contextmanager, nullcontext
import errno
import hashlib
import json
import os
from pathlib import Path
import time

from sqlalchemy.exc import DBAPIError

from .config import DatabaseTarget
from .connection import Connection, connect


class OperationBusy(RuntimeError):
    pass


@contextmanager
def operation_lock(target, path: Path, kind: str, key: str, *, blocking=True, database: Connection | None = None):
    """Yield an ownership check for writes following external I/O.

    PostgreSQL session locks must be explicitly released before returning the
    connection to its pool. A lost connection cannot continue publication.
    """
    if database is not None:
        if database.target != target:
            raise ValueError("The operation lock and borrowed database must have the same target")
        if database.in_transaction:
            raise ValueError("An operation lock cannot borrow an active SQL transaction")
    if not isinstance(target, DatabaseTarget) or target.storage.kind == "sqlite":
        with exclusive(path, blocking=blocking):
            yield lambda: None
        return
    with (nullcontext(database) if database is not None else closing(connect(target))) as db, db.session():
        acquired = None
        try:
            encoded = json.dumps([target.schema, kind, key], ensure_ascii=False, separators=(",", ":"))
            token = int.from_bytes(hashlib.sha256(encoded.encode()).digest()[:8], signed=True)
            backend = db.execute("SELECT pg_backend_pid()").fetchone()[0]
            try:
                if blocking:
                    db.execute("SELECT pg_advisory_lock(:token)", {"token": token}).fetchone()
                    acquired = True
                else:
                    acquired = db.execute("SELECT pg_try_advisory_lock(:token)", {"token": token}).fetchone()[0]
                    if not acquired:
                        raise OperationBusy("The operation lock is already held")
            except DBAPIError as error:
                if getattr(error.orig, "sqlstate", None) != "57014":
                    raise
                raise OperationBusy("Timed out waiting for the operation lock") from error

            def check():
                if db.execute("SELECT pg_backend_pid()").fetchone()[0] != backend:
                    raise RuntimeError("Operation lost its PostgreSQL lock connection")

            yield check
        except BaseException:
            if db.connection.invalidated:
                acquired = None
            raise
        finally:
            try:
                if acquired:
                    check()
                    if not db.execute("SELECT pg_advisory_unlock(:token)", {"token": token}).fetchone()[0]:
                        raise RuntimeError("Operation no longer owns its PostgreSQL lock")
                elif acquired is None:
                    db.connection.invalidate()
            except BaseException:
                db.connection.invalidate()
                raise


@contextmanager
def exclusive(path: Path, *, blocking=True):
    """Process-safe lock for one object, released when its holder exits."""
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+b") as handle:
        if os.name == "nt":
            import msvcrt
            if handle.tell() == 0:
                handle.write(b"0")
                handle.flush()
            while True:
                handle.seek(0)
                try:
                    msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                    break
                except OSError as error:
                    if error.errno not in {errno.EACCES, errno.EAGAIN, errno.EDEADLK}:
                        raise
                    if not blocking:
                        raise OperationBusy("The operation lock is already held") from error
                    time.sleep(0.05)
            try:
                yield
            finally:
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | (0 if blocking else fcntl.LOCK_NB))
            except BlockingIOError as error:
                raise OperationBusy("The operation lock is already held") from error
            try:
                yield
            finally:
                fcntl.flock(handle, fcntl.LOCK_UN)
