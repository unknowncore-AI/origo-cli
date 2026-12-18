"""Process-local admission and draining, without changing research intent."""
from __future__ import annotations

from contextlib import contextmanager, nullcontext
from contextvars import ContextVar
import hmac
import os
import threading


_current_operation = ContextVar("research_operation", default=None)


def interruption_requested():
    requested = _current_operation.get()
    return requested is not None and requested.is_set()


def check_interruption():
    if interruption_requested():
        raise InterruptedError("Research service is draining; transfer will resume after restart")


class Maintenance:
    def __init__(self, *, token=None, instance_id=None):
        self._token = os.environ.get("AROS_CONTROL_TOKEN", "") if token is None else token
        self.instance_id = os.environ.get("AROS_INSTANCE_ID") if instance_id is None else instance_id
        self.requested = threading.Event()
        self.shutdown_requested = threading.Event()
        self.quiescent = threading.Event()
        self._condition = threading.Condition()
        self._active = 0
        self._writers = 0
        self._finished = False
        self._connections = None

    def bind_storage(self, root):
        if root is None:
            return
        from pathlib import Path
        from .storage.sqlite_pool import SQLiteConnections
        with self._condition:
            if self._connections is None:
                self._connections = SQLiteConnections(root)
            elif self._connections.root != Path(root).absolute():
                raise ValueError("Maintenance belongs to one Research storage directory")
            if self.requested.is_set() or self._finished:
                self._connections.close()

    def authorized(self, authorization):
        scheme, _, credential = (authorization or "").partition(" ")
        return bool(self._token) and scheme.lower() == "bearer" and hmac.compare_digest(
            credential.encode("utf-8"), self._token.encode("utf-8"))

    @contextmanager
    def operation(self, *, allow_draining=False):
        with self._condition:
            admitted = not self._finished and (allow_draining or not self.requested.is_set())
            if admitted:
                self._active += 1
                self._writers += not allow_draining
        token = _current_operation.set(self.requested) if admitted and not allow_draining else None
        try:
            with self._connections.use() if admitted and self._connections is not None else nullcontext():
                yield admitted
        finally:
            if token is not None:
                _current_operation.reset(token)
            if admitted:
                with self._condition:
                    self._active -= 1
                    self._writers -= not allow_draining
                    self._condition.notify_all()

    def begin_quiesce(self):
        with self._condition:
            self.requested.set()
            if self._connections is not None:
                self._connections.close()
        receipt = {"state": "quiescent" if self.quiescent.is_set() else "quiescing"}
        if self.instance_id:
            receipt["instance_id"] = self.instance_id
        return receipt

    def begin_shutdown(self):
        self.shutdown_requested.set()
        return {**self.begin_quiesce(), "state": "draining"}

    def wait_quiescent(self):
        with self._condition:
            self._condition.wait_for(lambda: self._writers == 0)
            self.quiescent.set()

    def finish(self):
        with self._condition:
            self._finished = True
            if self._connections is not None:
                self._connections.close()
            self._condition.wait_for(lambda: self._active == 0)


def serve_until_shutdown(server, worker, *, initialize=None):
    maintenance = server.maintenance
    if worker.maintenance is not maintenance:
        raise ValueError("HTTP and worker must share one maintenance admission gate")

    def serve_http():
        try:
            server.serve_forever(poll_interval=0.1)
        finally:
            maintenance.begin_shutdown()

    serving = threading.Thread(target=serve_http, name="research-http")
    worker_closed = False
    try:
        serving.start()
        if initialize is not None:
            initialize()
        if not maintenance.requested.is_set():
            worker.start()
        maintenance.requested.wait()
        worker.close()
        worker_closed = True
        maintenance.wait_quiescent()
        maintenance.shutdown_requested.wait()
    finally:
        maintenance.begin_shutdown()
        if not worker_closed:
            worker.close()
        maintenance.finish()
        if serving.ident is not None:
            server.shutdown()
            serving.join()
        server.server_close()
