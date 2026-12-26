from collections import deque
from contextlib import contextmanager
from contextvars import ContextVar
from pathlib import Path
import sqlite3
from threading import Event, Lock
from time import monotonic

import sqlalchemy as sa
from sqlalchemy.pool import QueuePool

from .config import DOMAINS
from .source import source_lease


_current = ContextVar("sqlite_connections", default=None)
_opening = ContextVar("opening_sqlite_connections", default=None)


def connection_lease(path):
    owner = _current.get()
    if owner is not None and Path(path).absolute() in owner.paths:
        return owner.lease(Path(path).resolve())
    return source_lease(path)


class LeasedConnection(sqlite3.Connection):
    def close(self):
        super().close()
        lease = getattr(self, "source_lease", None)
        if lease is not None:
            lease.__exit__(None, None, None)
            self.source_lease = None


def leased_connect(connect, path, **options):
    lease = connection_lease(path)
    lease.__enter__()
    try:
        connection = connect(path, factory=LeasedConnection, **options)
    except BaseException:
        lease.__exit__(None, None, None)
        raise
    connection.source_lease = lease
    opening = _opening.get()
    if opening is not None:
        opening.append(connection)
    return connection


def _identity(path):
    status = path.stat()
    return status.st_dev, status.st_ino


class RetainedSQLitePool(QueuePool):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self._retired = False
        self._lifecycle_lock = Lock()

    def connect(self):
        opened = []
        token = _opening.set(opened)
        try:
            return super().connect()
        except BaseException:
            for connection in opened:
                connection.close()
            raise
        finally:
            _opening.reset(token)

    def _do_return_conn(self, record):
        with self._lifecycle_lock:
            if self._retired:
                record.close()
                self._dec_overflow()
            else:
                super()._do_return_conn(record)

    def retire(self):
        with self._lifecycle_lock:
            self._retired = True
            self.dispose()


def observe_identity(path, engine, *, pooled):
    @sa.event.listens_for(engine, "connect")
    def remember(connection, record):
        record.info["source_identity"] = _identity(path)

    if not pooled:
        return

    @sa.event.listens_for(engine, "checkout")
    def checkout(connection, record, proxy):
        try:
            current = _identity(path)
        except FileNotFoundError:
            current = None
        if record.info["source_identity"] != current:
            raise sa.exc.DisconnectionError("SQLite source was replaced")


# SQLite retries competing writers independently. A busy worker can repeatedly
# reacquire its file before an older request gets a chance to start.
_writers = {}
_writer_lock = Lock()


@contextmanager
def write_slot(connection):
    """Keep a FIFO position per open database through commit or rollback."""
    key = connection.info.get("source_identity")
    if key is None:  # Private in-memory database.
        yield None
        return

    with _writer_lock:
        queue = _writers.setdefault(key, deque())
        ready = Event() if queue else None
        queue.append(ready)
    try:
        yield ready
    finally:
        with _writer_lock:
            if queue[0] is ready:
                queue.popleft()
                if queue:
                    queue[0].set()
                else:
                    del _writers[key]
            else:
                queue.remove(ready)  # Timed out or interrupted before handoff.


def begin_write(connection, ready):
    db = connection.connection.driver_connection
    if ready is None:
        db.execute("BEGIN IMMEDIATE")
        return
    # Local waiters and competing processes share the existing timeout.
    timeout = db.execute("PRAGMA busy_timeout").fetchone()[0]
    start = monotonic()
    if not ready.wait(timeout / 1000):
        error = sqlite3.OperationalError("database is locked")
        error.sqlite_errorcode = sqlite3.SQLITE_BUSY
        error.sqlite_errorname = "SQLITE_BUSY"
        raise error
    left = max(0, timeout - int((monotonic() - start) * 1000))
    db.execute(f"PRAGMA busy_timeout={left}")
    try:
        db.execute("BEGIN IMMEDIATE")
    finally:
        db.execute(f"PRAGMA busy_timeout={timeout}")


class SQLiteConnections:
    def __init__(self, root):
        self.root = Path(root).absolute()
        self.paths = frozenset(self.root / (domain + ".sqlite") for domain in DOMAINS)
        self._engines = {}
        self._closed = False
        self._lock = Lock()
        self._leases = {}
        self._lease_lock = Lock()

    @contextmanager
    def lease(self, path):
        with self._lease_lock:
            lease, users = self._leases.get(path, (None, 0))
            if not users:
                lease = source_lease(path)
                lease.__enter__()
            self._leases[path] = lease, users + 1
        try:
            yield
        finally:
            with self._lease_lock:
                lease, users = self._leases[path]
                if users == 1:
                    del self._leases[path]
                    lease.__exit__(None, None, None)
                else:
                    self._leases[path] = lease, users - 1

    @contextmanager
    def use(self):
        token = _current.set(self)
        try:
            yield
        finally:
            _current.reset(token)

    def get_engine(self, target, factory):
        path = target.local_path.absolute()
        if path not in self.paths:
            return None
        with self._lock:
            if self._closed:
                return None
            if path not in self._engines:
                engine = factory(target)
                self._engines[path] = engine
            return self._engines[path]

    def close(self):
        with self._lock:
            self._closed = True
            for engine in self._engines.values():
                engine.pool.retire()
            self._engines.clear()


def current_engine(target, factory):
    owner = _current.get()
    if owner is None or target.storage.kind != "sqlite" or str(target.local_path) == ":memory:":
        return None
    return owner.get_engine(target, factory)
