"""Advance durable research domains; model turns continue in the Rust host."""
from __future__ import annotations

from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import logging
import json
import random
import threading
import time

from .client import HarnessError
from .external_tools import ExternalTools
from .maintenance import Maintenance
from .loop_work import LoopWorkBusy, nonblocking
from .work_discovery import DiscoveryPage, KnowledgeWork, PendingResearch, ScopedWork
from .support_tool_errors import tool_failures
from .work_fairness import WorkFairness
from .work_queue import WorkQueue
from .work_scopes import RESEARCH_WORK

LOG = logging.getLogger(__name__)
INTERACTIVE = {"session", "context", "copilot", "main_tools"}
CONTROL = {"control", "group_control", "purge"}


def retry_delay(attempt):
    ceiling = min(300, 30 * 2 ** min(attempt - 1, 4))
    return random.uniform(ceiling / 2, ceiling)


class ResearchWorker:
    def __init__(self, application, *, workers: int = 16, background_workers: int | None = None,
                 interval: float = 1.0, maintenance=None):
        self.application = application
        self.interval = interval
        self.maintenance = maintenance if maintenance is not None else Maintenance()
        self.maintenance.bind_storage(getattr(application, "data_dir", None))
        self.pool = ThreadPoolExecutor(max_workers=workers, thread_name_prefix="research")
        background_workers = workers if background_workers is None else background_workers
        self.background_pool = ThreadPoolExecutor(max_workers=background_workers, thread_name_prefix="research-background")
        self.control_pool = ThreadPoolExecutor(max_workers=workers, thread_name_prefix="research-control")
        self.capacity = {"interactive": workers, "background": background_workers, "control": workers}
        self.stopped = self.maintenance.requested
        self.changed = threading.Event()
        self.lock = threading.Lock()
        self.active: set[tuple[str, str]] = set()
        self.retired_active: set[tuple[str, str]] = set()
        self.requested: set[tuple[str, str]] = set()
        self.refresh_discovery = False
        self.retry_at: dict[tuple[str, str], float] = {}
        self.failure_attempts: dict[tuple[str, str], int] = {}
        self.poll_at: dict[tuple[str, str], float] = {}
        self.work_at: dict[tuple[str, str], float] = {}
        self.fairness = WorkFairness()
        self.knowledge_demand: set[tuple[str, str]] = set()
        self.prefer_demand = True
        self.knowledge_file_scan = {}
        self.discovery = PendingResearch(application, background_capacity=background_workers,
                                         work_snapshot=self._knowledge_work, requested_work=self._unscoped_work)
        self.discovered: dict[str, set[tuple[str, str]]] = {}
        self.paged_sources: set[str] = set()
        self.discovery_pool = None
        from .legacy_run_bindings import attach
        self.research_bindings = attach(application)
        self.bindings_thread = (threading.Thread(
            target=lambda: self.research_bindings.recover(stop=self.stopped),
            name="research-directory-recovery") if self.research_bindings is not None else None)
        self.thread = threading.Thread(target=self._run, name="research-continuation")

    def start(self):
        if self.bindings_thread is not None:
            self.bindings_thread.start()
        self.thread.start()

    def wake(self, session_id: str | None):
        if self.stopped.is_set():
            return
        with self.lock:
            if session_id is not None:
                for kind in ("control", "session"):
                    key = (kind, session_id)
                    self.requested.add(key)
                    self.retry_at.pop(key, None)
                if "requests" in self._discovery_sources():
                    key = ("discover", "requests")
                    self.requested.add(key)
                    self.retry_at.pop(key, None)
            else:
                self.refresh_discovery = True
        self.changed.set()

    def close(self):
        self.maintenance.begin_quiesce()
        self.changed.set()
        if self.thread.ident is not None:
            self.thread.join()
        if self.bindings_thread is not None and self.bindings_thread.ident is not None:
            self.bindings_thread.join()
        if self.discovery_pool is not None:
            self.discovery_pool.shutdown(wait=True, cancel_futures=True)
        self.pool.shutdown(wait=True, cancel_futures=True)
        self.background_pool.shutdown(wait=True, cancel_futures=True)
        self.control_pool.shutdown(wait=True, cancel_futures=True)
        with self.lock:
            self.active.clear()
            self.retired_active.clear()

    def _run(self):
        sources = self._discovery_sources()
        self.discovery_pool = ThreadPoolExecutor(max_workers=len(sources), thread_name_prefix="research-discovery")
        with self.lock:
            now = time.monotonic()
            for index, name in enumerate(sources):
                self.poll_at.setdefault(("discover", name), now + self.interval * index / len(sources))
        while not self.stopped.is_set():
            self.changed.clear()
            wake_at = time.monotonic() + self.interval
            try:
                with self.lock:
                    pending = {("discover", name) for name in sources}
                    if self.refresh_discovery:
                        self.requested.update(pending)
                        for key in pending:
                            self.retry_at.pop(key, None)
                        self.refresh_discovery = False
                    for items in self.discovered.values():
                        pending.update(items)
                    pending.update(self.requested)
                    now = time.monotonic()
                    self.work_at = {key: self.work_at.get(key, now) for key in pending | self.active}
                    ready = pending - self.active
                    ready = [key for key in ready if self.retry_at.get(key, 0) <= now
                             and (key in self.requested or self.poll_at.get(key, 0) <= now)]
                    if "requests" in sources:
                        ready = [key for key in ready if key[0] not in RESEARCH_WORK
                                 or key in self.discovery.work_scopes]
                    scopes = {key: self._work_scope(key) for key in pending | self.active}
                    self.fairness.retain(scopes.values())
                    occupied = Counter(scopes[key] for key in self.active if key[0] != "discover")
                    available = {lane: capacity - sum(key[0] != "discover" and self._lane(key) == lane
                                                     for key in self.active)
                                 for lane, capacity in self.capacity.items()}
                    selected = []
                    queue = WorkQueue(ready, scopes, lane=self._lane, demanded=self.knowledge_demand,
                                      requested=self.requested, work_at=self.work_at)
                    while True:
                        candidates = queue.heads(available)
                        if not candidates:
                            break
                        key = self._choose(candidates, scopes, occupied)
                        lane = self._lane(key)
                        selected.append(key)
                        self.work_at[key] = time.monotonic()
                        queue.remove(key)
                        if key[0] != "discover":
                            available[lane] -= 1
                            occupied[scopes[key]] += 1
                        urgent = key in self.knowledge_demand
                        if key[0] != "discover":
                            self.fairness.admitted(scopes[key])
                        if lane == "background" and key[0] != "discover":
                            self.prefer_demand = not urgent
                    self.poll_at = {key: value for key, value in self.poll_at.items() if key in pending or key in self.active}
                    self.active.update(selected)
                    self.requested.difference_update(selected)
                    for source, items in self.discovered.items():
                        if source == "knowledge" or source in self.paged_sources:
                            items.difference_update(selected)
                    deadlines = (max(self.retry_at.get(key, 0),
                                     0 if key in self.requested else self.poll_at.get(key, 0))
                                 for key in pending - self.active)
                    wake_at = min((deadline for deadline in deadlines if now < deadline < wake_at), default=wake_at)
                for key in selected:
                    if not self.stopped.is_set():
                        executor = (self.discovery_pool if key[0] == "discover" else
                                    self.control_pool if key[0] in CONTROL else
                                    self.pool if key[0] in INTERACTIVE else self.background_pool)
                        self._submit(executor, key)
            except Exception:
                LOG.exception("Could not schedule pending research work")
            self.changed.wait(max(0, wake_at - time.monotonic()))

    def _submit(self, executor, key):
        ownership = "pending"

        def advance():
            nonlocal ownership
            with self.lock:
                if ownership != "pending":
                    return
                ownership = "started"
            self._advance(key)

        try:
            executor.submit(advance)
        except Exception:
            with self.lock:
                if ownership != "pending":
                    return
                ownership = "withdrawn"
                self.active.discard(key)
                if key in self.retired_active:
                    self.retired_active.discard(key)
                    self.changed.set()
                    return
                self.requested.add(key)
                first_failure = key not in self.failure_attempts
                attempt = self.failure_attempts.get(key, 0) + 1
                self.failure_attempts[key] = attempt
                self.retry_at[key] = time.monotonic() + retry_delay(attempt)
            if first_failure:
                LOG.exception("Could not schedule research work for %s/%s", *key)
            self.changed.set()

    @staticmethod
    def _lane(key):
        if key[0] in CONTROL:
            return "control"
        return "interactive" if key[0] in INTERACTIVE else "background"

    def _choose(self, ready, scopes, occupied):
        background = {key for key in ready if key[0] != "discover" and self._lane(key) == "background"}
        alternate = (any(key in self.knowledge_demand for key in background)
                     and any(key not in self.knowledge_demand for key in background))
        self.fairness.prepare((scopes[key] for key in ready), occupied)

        def order(key):
            urgent = key in self.knowledge_demand
            rank = int(alternate and key in background and urgent != self.prefer_demand)
            return (key[0] != "discover", self.fairness.order(scopes[key]), rank,
                    self.work_at[key], key not in self.requested, key)

        return min(ready, key=order)

    def _work_scope(self, key):
        scope = self.discovery.work_scopes.get(key)
        if scope is None and key[0] in {"acquisition", "knowledge_search", "knowledge_overview", "knowledge_synthesis", "knowledge_user_task", "knowledge_semantic", "knowledge_maintenance"}:
            scope = json.loads(key[1])["scope"]
        if scope is not None:
            return ("material", *(scope.get(field) for field in ("user_id", "workspace_id", "project_id")))
        return ("unscoped",)

    def _discovery_sources(self):
        return self.discovery.sources()

    def _knowledge_work(self):
        with self.lock:
            now = time.monotonic()
            retained = {key for key in self.discovered.get("knowledge", ())
                        if self.retry_at.get(key, 0) <= now and self.poll_at.get(key, 0) <= now}
            return set(self.active), retained

    def _unscoped_work(self):
        with self.lock:
            return [key for key in self.requested if key[0] in RESEARCH_WORK
                    and key not in self.discovery.work_scopes]

    def _support_pending(self):
        for name, source in self._discovery_sources().items():
            if name != "sessions":
                yield from source()

    @staticmethod
    def _purged_keys(plan, pending):
        records = plan["records"]
        sessions = set(plan["session_ids"])
        keys = {(kind, sid) for sid in sessions for kind in ("session", "control", "memory", "dialogue_capture",
            "spirit_memory_admit", "spirit_memory_files", "progress_admit", "history_capture", "history_admit", "history_files")}
        keys.update((kind, run) for batch in plan["batches"] for run in batch["run_ids"]
                    for kind in ("main_tools", "support_tools", "run_statistics"))
        for kind, field in (("context", "context_request_ids"), ("progress_job", "progress_job_ids"),
                            ("copilot", "copilot_message_ids"), ("spirit_memory", "spirit_memory_job_ids"),
                            ("trace_export", "trace_export_ids"), ("notification_delivery", "notification_delivery_ids"),
                            ("group_control", "group_control_ids")):
            keys.update((kind, ident) for ident in records.get(field, ()))
        keys.update(key for key in pending if key[0] == "explanation" and json.loads(key[1])["session_id"] in sessions)
        for domain, data in plan["support"]["domains"].items():
            if domain in {"ttcs", "knowledge"}:
                kind = "ttcs_files" if domain == "ttcs" else "knowledge_trace"
                keys.update((kind, ident) for ident in data.get("trace_export_ids", ()))
            for task in data["tasks"]:
                kind = task["kind"]
                if kind in {"ttcs", "memory_job", "knowledge_native", "knowledge_logical"}:
                    work = {"ttcs": "ttcs", "memory_job": "history_job",
                            "knowledge_native": "knowledge", "knowledge_logical": "knowledge"}[kind]
                    keys.add((work, task["id"]))
                elif kind in {"knowledge_overviews", "knowledge_syntheses"}:
                    work = "knowledge_overview" if kind == "knowledge_overviews" else "knowledge_synthesis"
                    keys.add((work, json.dumps({"operation_id": task["operation_id"], "scope": task["scope"]}, sort_keys=True)))
        return keys

    def _advance(self, key):
        with self.maintenance.operation() as admitted:
            if not admitted:
                with self.lock:
                    self.active.discard(key)
                    self.retired_active.discard(key)
                return
            self._advance_admitted(key)

    @nonblocking()
    def _advance_admitted(self, key):
        retired = set()
        try:
            with self.lock:
                if key in self.retired_active:
                    retired.add(key)
                    return
            kind, ident = key
            if kind == "discover":
                with self.lock:
                    retained = self.discovered.get(ident)
                    if ident in self.paged_sources and retained:
                        return
                observed_at = time.monotonic()
                discovered = self._discovery_sources()[ident]()
                pending = set(discovered)
                with self.lock:
                    if isinstance(discovered, KnowledgeWork):
                        current = self.discovered.get(ident, set())
                        pending = ((current & pending & discovered.retained)
                                   | (pending - discovered.retained - self.active))
                        pending = {item for item in pending if self.poll_at.get(item, 0) <= observed_at
                                   and self.retry_at.get(item, 0) <= time.monotonic()}
                        self.knowledge_demand = discovered.demanded & (pending | self.active)
                    elif isinstance(discovered, DiscoveryPage) or (isinstance(discovered, ScopedWork) and discovered.paged):
                        self.paged_sources.add(ident)
                        pending = {item for item in pending - self.active
                                   if self.poll_at.get(item, 0) <= observed_at
                                   and self.retry_at.get(item, 0) <= time.monotonic()}
                    else:
                        self.paged_sources.discard(ident)
                    self.discovered[ident] = pending
                    if isinstance(discovered, ScopedWork):
                        self.discovery.work_scopes.update(discovered.scopes)
                    current = self.active | self.requested
                    for items in self.discovered.values():
                        current.update(items)
                    self.discovery.work_scopes = {item: scope for item, scope in self.discovery.work_scopes.items()
                                                  if item in current}
            elif kind == "session":
                if self._advance_session(ident):
                    retired.add(key)
            elif kind in {"main_tools", "support_tools"}:
                pending = True
                if kind == "support_tools":
                    try:
                        pending = bool(self.application.gateway.pending_tools(ident))
                    except HarnessError as error:
                        if error.status != 404:
                            raise
                if pending and self._advance_tools(ident):
                    retired.add(key)
            elif kind == "control":
                if self._advance_control(ident):
                    retired.add(key)
            elif kind == "purge":
                from .purge import ResearchPurge
                with self.application.service() as service:
                    result = ResearchPurge(self.application, service).advance(ident)
                    if result["status"] == "completed":
                        plan = json.loads(service.store.one("SELECT plan FROM research_purges WHERE command_id=:id",
                                                            {"id": ident})["plan"])
                        with self.lock:
                            pending = self.active | self.requested | self.retry_at.keys() | self.failure_attempts.keys() | self.poll_at.keys()
                            for items in self.discovered.values():
                                pending.update(items)
                            retired.update(self._purged_keys(plan, pending))
                            for sid in plan["session_ids"]:
                                self.discovery.spirit_memory_candidates.pop((service.db.target, sid), None)
            elif kind == "group_control":
                from .group_commands import GroupCommands
                with self.application.service() as service:
                    result = GroupCommands(service).advance_control(ident)
                for delivery in result["deliveries"]:
                    self.wake(delivery["session_id"])
            elif kind == "memory":
                from .capture import publish_committed
                with self.application.service() as service:
                    publish_committed(service, ident, self.application.memory())
            elif kind == "dialogue_capture":
                from .capture import publish_dialogue
                with self.application.service() as service:
                    publish_dialogue(service, ident, self.application.memory())
            elif kind in {"spirit_memory", "spirit_memory_admit"}:
                from .spirit.memory_access import owner
                with self.application.service() as service:
                    memory = owner(self.application, service)
                    if kind == "spirit_memory":
                        memory.advance(ident)
                    else:
                        shared = service.read_shared_context(ident)
                        memory.request(ident, shared_snapshot=shared)
            elif kind == "spirit_memory_files":
                from .spirit.memory_access import sync_files
                with self.application.service() as service:
                    sync_files(self.application, service, ident)
            elif kind == "explanation":
                from .step_explanations import admit, advance
                request = json.loads(ident)
                with self.application.service() as service:
                    job_id = request.get("job_id")
                    if job_id is None:
                        job = admit(service, request["session_id"], request["step_id"], request["language"])
                        job_id = job["id"] if job else None
                    if job_id is not None:
                        advance(service, job_id)
            elif kind in {"copilot", "progress_job", "progress_admit"}:
                from .observers import copilot
                from . import progress
                with self.application.service() as service:
                    if kind == "copilot":
                        copilot.advance(service, ident)
                    else:
                        job_id = progress.admit(service, ident) if kind == "progress_admit" else ident
                        if job_id is not None:
                            progress.advance(service, job_id)
            elif kind == "run_statistics":
                from .purge import session_selected
                from .run_statistics import advance
                with self.application.service() as service:
                    owner = service.store.one("SELECT session_id FROM research_runs WHERE id=:id", {"id": ident})
                    if owner is None or session_selected(service, owner["session_id"]):
                        retired.add(key)
                    else:
                        advance(service, ident)
            elif kind == "trace_export":
                from .trace_files import advance
                with self.application.service() as service:
                    advance(service, ident, blocking=False)
            elif kind in {"notification_projection", "notification_delivery"}:
                from .notifications.worker import advance
                advance(self.application, kind, ident)
            elif kind == "context":
                from .context_recovery import ContextRecovery
                from .core.execution_control import interrupted
                with self.application.service() as service:
                    request = service.store.require("research_context_requests", ident)
                    if not interrupted(service, request["session_id"]):
                        ContextRecovery(self.application, service).advance(ident)
            elif kind in {"history_capture", "history_admit", "history_job", "history_files"}:
                from .long_memory_access import capture, admit, advance, sync_files
                operation = {"history_capture": capture, "history_admit": admit,
                             "history_job": advance, "history_files": sync_files}[kind]
                with self.application.service() as service:
                    if kind == "history_job":
                        operation(self.application, service, ident, on_run_observed=lambda snapshot:
                            ExternalTools(self.application.gateway, self.application.tool_handlers(service), state_path=service.db.target).advance(snapshot,
                                observations=tool_failures(self.application.data_dir, self.application.storage,
                                                           snapshot, "Memory/Navigator")))
                    else:
                        operation(self.application, service, ident)
            elif kind == "memory_index":
                from .capture import backfill_sources
                with self.application.service() as service:
                    backfill_sources(service, self.application.memory().dreaming)
            elif kind == "dreaming_auto":
                from .support_api import SupportAPI
                SupportAPI(self.application).dreaming().auto_tick(json.loads(ident))
            else:
                self._advance_support(kind, ident)
            with self.lock:
                self.retry_at.pop(key, None)
                self.failure_attempts.pop(key, None)
        except LoopWorkBusy:
            pass
        except Exception as error:
            with self.lock:
                if key in self.retired_active:
                    retired.add(key)
                    return
            from .continuation_errors import category
            failure = category(error)
            if failure == "contention":
                with self.lock:
                    self.retry_at[key] = time.monotonic() + self.interval
                return
            held = False
            if failure in {"contract", "internal"} and key[0] in {"session", "main_tools", "context"}:
                try:
                    held = self._interrupt_continuation(key, failure)
                except Exception:
                    LOG.exception("Could not retain the continuation interruption for %s/%s", *key)
            with self.lock:
                first_failure = key not in self.failure_attempts
                attempt = self.failure_attempts.get(key, 0) + 1
                self.failure_attempts[key] = attempt
                if held:
                    self.retry_at.pop(key, None)
                else:
                    self.retry_at[key] = time.monotonic() + retry_delay(attempt)
            if first_failure:
                LOG.exception("Research continuation %s (%s) for %s/%s",
                              "interrupted" if held else "deferred", failure, *key)
        finally:
            with self.lock:
                self.retired_active.update(retired & self.active)
                if key in self.retired_active:
                    retired.add(key)
                    self.retired_active.discard(key)
                self.active.discard(key)
                self.poll_at[key] = time.monotonic() + self.interval
                self.requested.difference_update(retired)
                self.knowledge_demand.difference_update(retired)
                for pending in self.discovered.values():
                    pending.difference_update(retired)
                for item in retired:
                    self.poll_at.pop(item, None)
                    self.retry_at.pop(item, None)
                    self.failure_attempts.pop(item, None)
                    self.discovery.work_scopes.pop(item, None)
            self.changed.set()

    def _interrupt_continuation(self, key, failure):
        from .core.execution_control import interrupt_continuation
        kind, ident = key
        with self.application.service() as service:
            if kind == "session":
                session_id = ident
            else:
                table = "research_runs" if kind == "main_tools" else "research_context_requests"
                row = service.store.one(f"SELECT session_id FROM {table} WHERE id=:id", {"id": ident})
                if row is None:
                    return False
                session_id = row["session_id"]
                run_id = ident if kind == "main_tools" else service.store.require(table, ident)["run_id"]
                run = service.store.require("research_runs", run_id)
                if run["kind"] == "dialogue" or (run["kind"] == "branch" and run["step_id"] is None):
                    return False
            message = (
                "Research continuation stopped because data has an incompatible format."
                if failure == "contract" else
                "Research continuation stopped because of an internal error."
            )
            interrupt_continuation(service, session_id, code=f"continuation_{failure}_error",
                                   message=message, work={"kind": kind, "id": ident})
        self.wake(session_id)
        return True

    def _advance_control(self, session_id):
        from .core.dispatch import dispatch_domain_controls
        from .purge import session_selected
        with self.application.service() as service:
            if session_selected(service, session_id):
                return True
            try:
                dispatch_domain_controls(service, session_id)
            except Exception:
                if not session_selected(service, session_id):
                    raise
                return True

    def _advance_session(self, session_id):
        with self.application.service() as service:
            from .purge import session_selected
            if session_selected(service, session_id):
                return True
            try:
                from .core.execution_control import dispatch_controls, interrupted
                dispatch_controls(service, session_id)
                if interrupted(service, session_id):
                    return
                with self.lock:
                    self.requested.add(("spirit_memory_files", session_id))
                    if self.application.universe_executable and self.application.has_domain("long_memory"):
                        self.requested.add(("history_files", session_id))
                service.advance(session_id, include_snapshot=False, observe_runs=False)
                from .core.dispatch import pending_runs
                runs = pending_runs(service, session_id)
                with self.lock:
                    self.requested.update(("main_tools", run["id"]) for run in runs)
            except Exception:
                if not session_selected(service, session_id):
                    raise
                return True

    def _advance_tools(self, run_id):
        from .core.dispatch import collect_run, refresh
        from .core.execution_control import interrupted
        from .purge import session_selected
        with self.application.service() as service:
            row = service.store.one("SELECT session_id,actor,kind,consumed,revision FROM research_runs WHERE id=:run", {"run": run_id})
            if row is None:
                return True
            session_id = row["session_id"]
            try:
                session = service.store.require("research_sessions", session_id)
                if session_selected(service, session_id):
                    return True
                if interrupted(service, session_id):
                    return
                if row["kind"] != "auxiliary":
                    collect_run(service, run_id)
                    observed = service.store.one("SELECT consumed,revision FROM research_runs WHERE id=:id", {"id": run_id})
                    if observed is None:
                        raise KeyError(run_id)
                    if (observed["consumed"], observed["revision"]) != (row["consumed"], row["revision"]):
                        self.wake(session_id)
                    if observed["consumed"]:
                        self.wake(session_id)
                        return
                if row["consumed"] or session["paused"] or session["cancelled"]:
                    return
                if row["kind"] != "auxiliary" and self.application.universe_executable:
                    from .context_recovery import ContextRecovery
                    requests = ContextRecovery(self.application, service).automatic(session_id, run_id=run_id)
                    with self.lock:
                        self.requested.update(("context", request["job_id"]) for request in requests)
                admitted = self.application.gateway.pending_tools(run_id)
                if not admitted:
                    return
                refresh(service, run_id)
                observed = service.store.one("SELECT status,snapshot FROM research_runs WHERE id=:run", {"run": run_id})
                if not observed["snapshot"]:
                    return
                current = json.loads(observed["snapshot"])

                def control(run, call):
                    domain = run["spec"]["domain"]
                    handler = service.handle_active if call["name"] == "active" else service.handle_session
                    handled = handler(
                        domain.get("session_id", session_id), call["arguments"], actor=row["actor"],
                        run_id=run["spec"]["run_id"], tool_call_id=call["tool_call_id"],
                    )
                    return handled.get("result")

                handlers = {"active": control, "session": control, **self.application.tool_handlers(service)}
                ExternalTools(self.application.gateway, handlers, state_path=service.db.target).advance(current, admitted_calls=admitted,
                    observations=tool_failures(self.application.data_dir, self.application.storage, current, row["actor"]))
            except Exception:
                if not session_selected(service, session_id):
                    raise
                return True

    def _advance_support(self, kind, ident):
        from .support_api import SupportAPI
        if kind == "knowledge":
            from .core.execution_control import interrupted
            with self.application.service() as research:
                work = research.store.one("SELECT session_id FROM research_support_work WHERE kind='knowledge' AND task_id=:id",
                                          {"id": ident})
                if work is not None and interrupted(research, work["session_id"]):
                    return
        api = SupportAPI(self.application)
        if kind == "dreaming_files":
            api.dreaming().export_files(ident)
            return
        if kind == "knowledge_maintenance":
            from contextlib import closing
            from .knowledge.maintenance import KnowledgeMaintenance
            request = json.loads(ident)
            with closing(api.knowledge(request["scope"])) as service:
                KnowledgeMaintenance(service).advance(request["scope"])
            return
        if kind == "knowledge_files":
            from contextlib import closing
            from .knowledge.document_files import KnowledgeDocumentFiles
            with closing(api.knowledge()) as service:
                self.knowledge_file_scan = KnowledgeDocumentFiles(service).advance(**self.knowledge_file_scan)
            return
        if kind == "knowledge_semantic":
            from contextlib import closing
            from .knowledge.semantic import KnowledgeSemantic
            request = json.loads(ident)
            with closing(api.knowledge(request["scope"])) as service:
                KnowledgeSemantic(service).advance(request["scope"])
            return
        if kind == "knowledge_trace":
            from contextlib import closing
            from .auxiliary_recovery import continuation_for
            with closing(api.knowledge()) as service:
                service.trace().advance(ident, continuation=lambda:
                    continuation_for(self.application) if self.application.has_domain("continuation") else None)
            return
        if kind == "ttcs_files":
            api.ttcs().export_file(ident)
            return
        if kind == "knowledge_user_task":
            from contextlib import closing
            request = json.loads(ident)
            with closing(api.knowledge(request["scope"])) as service:
                service.user_tasks().resume(request["operation_id"], scope=request["scope"])
            return
        if kind in {"knowledge_overview", "knowledge_synthesis"}:
            request = json.loads(ident)
            service = api.knowledge(request["scope"])
            try:
                resume = service.resume_overview if kind == "knowledge_overview" else service.resume_synthesis
                receipt = resume(request["operation_id"], scope=request["scope"])
                with self.application.service() as research:
                    for run_id in receipt["run_ids"]:
                        if research.store.one("SELECT id FROM research_runs WHERE id=:id", {"id": run_id}):
                            continue
                        child = self.application.gateway.get(run_id)
                        if child["spec"]["domain"].get("session_id"):
                            research.observe_related_run(child, actor="Knowledge")
            finally:
                service.close()
            return
        if kind in {"acquisition", "knowledge_search"}:
            request = json.loads(ident)
            service = api.knowledge(request["scope"])
            try:
                if kind == "acquisition":
                    service.advance_acquisition_item(request["operation_id"], request["ordinal"], scope=request["scope"])
                else:
                    service.resume_search(request["operation_id"], scope=request["scope"])
            finally:
                service.close()
                if kind == "acquisition":
                    self.discovery.acquisitions.release(ident)
            self.changed.set()
            return
        if kind == "knowledge":
            service = api.knowledge()
            try:
                owner = service.tasks().owner(ident)
                if owner is not None:
                    receipt = service.tasks().advance(ident, **owner)
                    if receipt["status"] in {"completed", "failed", "cancelled"}:
                        receipt = service.tasks().current_receipt(ident, **owner)
                else:
                    service.resume_submission(ident)
                    receipt = service.collect(ident)
                if receipt["status"] in {"completed", "failed", "cancelled"}:
                    from .support_results import publish_knowledge
                    with self.application.service() as research:
                        publish_knowledge(research, receipt)
            finally:
                service.close()
            return
        service = api.ttcs() if kind == "ttcs" else api.dreaming()
        if kind == "ttcs":
            from .support_controls import sync_ttcs
            with self.application.service() as research:
                work = sync_ttcs(research, service, ident)
        else:
            work = service.sync(ident)
        runs = work["runs"] if kind == "ttcs" else [work["run"]]
        with self.application.service() as research:
            delivery = ExternalTools(self.application.gateway, self.application.tool_handlers(research), state_path=research.db.target)
            for run in runs:
                if run is None or not run.get("run_id") or run["status"] == "pending":
                    continue
                if kind == "ttcs" and run["status"] in {"completed", "failed", "cancelled"}:
                    continue
                current = self.application.gateway.get(run["run_id"])
                actor = "TTCS/" + run["role"] if kind == "ttcs" else "Dreaming"
                if current["spec"]["domain"].get("session_id"):
                    research.observe_related_run(current, actor=actor)
                delivery.advance(current, observations=tool_failures(
                    self.application.data_dir, self.application.storage, current, actor))
            if kind == "ttcs" and work["terminal"] and all(item.get("events_complete") for item in work["runs"]):
                from .support_results import publish_ttcs
                publish_ttcs(research, service.collect(ident, "research-support"))
        if kind == "dreaming" and work["status"] in {"ready", "publishing"}:
            service.publish(ident)
