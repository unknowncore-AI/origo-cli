"""Read pending domain identities without advancing their research state."""
from __future__ import annotations

import json
from dataclasses import dataclass, field


class DiscoveryPage(list[tuple[str, str]]):
    pass


@dataclass
class ScopedWork:
    items: list
    scopes: dict
    paged: bool = field(default=False, kw_only=True)

    def __iter__(self):
        return iter(self.items)


@dataclass
class KnowledgeWork(ScopedWork):
    retained: set
    demanded: set = field(default_factory=set)


class PendingResearch:
    def __init__(self, application, *, background_capacity=16, work_snapshot=None, requested_work=None):
        self.app = application
        self.work_snapshot = work_snapshot or (lambda: (set(), set()))
        self.requested_work = requested_work or (lambda: [])
        self.spirit_memory_candidates = {}
        self.observer_positions = {}
        self.run_statistics_positions = {}
        self.work_scopes = {}
        from .knowledge.work import AcquisitionDiscovery, KnowledgeDiscovery
        from .knowledge.demand import DemandDiscovery
        self.acquisitions = AcquisitionDiscovery(background_capacity)
        self.knowledge_work = KnowledgeDiscovery(background_capacity)
        self.knowledge_demand = DemandDiscovery(background_capacity)

    def sources(self):
        return {name: getattr(self, name) for name in (
            "requests", "controls", "purges", "sessions", "tools", "groups", "spirit_memory", "explanations", "copilot", "progress", "trace_files", "run_statistics", "notifications",
            "ttcs", "dreaming", "context", "capture", "long_memory", "knowledge", "knowledge_files",
        )}

    def requests(self):
        items = self.requested_work()
        if not items:
            return ScopedWork([], {})
        with self.app.service() as service:
            return self._research(service, items)

    @staticmethod
    def _research(service, items, *, paged=False):
        from .work_scopes import research_scopes, RESEARCH_WORK
        items = list(items)
        scopes = research_scopes(service, items)
        # A record can disappear after discovery. Keep the page drainable so
        # its remaining items and subsequent pages can still be admitted.
        scopes.update((key, None) for key in items if key[0] in RESEARCH_WORK and key not in scopes)
        return ScopedWork(items, scopes, paged=paged)

    def sessions(self):
        with self.app.service() as service, service.db.session():
            return self._research(service, (("session", ident) for ident in service.pending_sessions()))

    def tools(self):
        from .core.dispatch import pending_runs
        from .storage.sql import json_array_length
        with self.app.service() as service, service.db.session():
            items = [("main_tools", row["id"]) for row in pending_runs(service)]
            external = json_array_length(service.db.dialect, "r.control_data", "spec", "external_tools")
            rows = service.store.all(f"""SELECT r.id FROM research_runs r
                JOIN research_sessions s ON s.id=r.session_id
                WHERE r.kind='auxiliary' AND r.consumed=0 AND r.status IN ('ready','running','waiting')
                  AND s.paused=0 AND s.cancelled=0 AND {external}>0""")
            return self._research(service, [*items, *(("support_tools", row["id"]) for row in rows)])

    def controls(self):
        from .core.execution_control import retired_restart_commands
        with self.app.service() as service, service.db.session():
            rows = service.store.all("""SELECT session_id FROM research_outbox
                WHERE operation IN ('domain_control','domain_interruption') AND state='pending'
                GROUP BY session_id ORDER BY MIN(seq)""")
            sessions = dict.fromkeys(row["session_id"] for row in (*rows, *retired_restart_commands(service)))
            return self._research(service, (("control", ident) for ident in sessions))

    def purges(self):
        with self.app.service() as service:
            return self._research(service, (("purge", row["command_id"]) for row in service.store.all(
                "SELECT command_id FROM research_purges WHERE status='pending' ORDER BY created_at,command_id")))

    def groups(self):
        from .group_commands import GroupCommands
        with self.app.service() as service:
            return self._research(service, (("group_control", ident) for ident in GroupCommands(service).pending_controls()))

    def spirit_memory(self):
        from .spirit.memory_access import owner, pending_files
        with self.app.service() as service:
            memory = owner(self.app, service)
            items = [("spirit_memory_files", ident) for ident in pending_files(service)]
            items.extend(("spirit_memory", ident) for ident in memory.pending_ids())
            items.extend(("spirit_memory_admit", ident)
                         for ident in memory.due_sessions(cache=self.spirit_memory_candidates))
            return self._research(service, items)

    def explanations(self):
        from .step_explanations import pending
        with self.app.service() as service, service.db.session():
            return self._research(service, (("explanation", json.dumps(item, sort_keys=True)) for item in pending(service)))

    def copilot(self):
        from .observers import copilot
        with self.app.service() as service, service.db.session():
            return self._research(service, copilot.pending(service, positions=self.observer_positions), paged=True)

    def progress(self):
        from . import progress
        with self.app.service() as service, service.db.session():
            return self._research(service, progress.pending(service, positions=self.observer_positions), paged=True)

    def trace_files(self):
        from .trace_files import pending
        with self.app.service() as service, service.db.session():
            return self._research(service, (("trace_export", ident) for ident in pending(service, ready_only=True)))

    def notifications(self):
        from .notifications.worker import pending
        items = list(pending(self.app))
        if not items:
            return ScopedWork([], {})
        with self.app.service() as service:
            return self._research(service, items)

    def run_statistics(self):
        from .run_statistics import pending
        with self.app.service() as service, service.db.session():
            return self._research(service, (("run_statistics", run_id)
                                 for run_id in pending(service, positions=self.run_statistics_positions)), paged=True)

    def ttcs(self):
        from .support_api import SupportAPI
        from .work_scopes import domain_scopes
        items, scopes = [], {}
        if self.app.has_domain("ttcs"):
            service = SupportAPI(self.app).ttcs()
            items = [("ttcs", ident) for ident in service.pending_ids()]
            items.extend(("ttcs_files", ident) for ident in service.pending_file_exports())
            scopes = domain_scopes(service, items, "ttcs_tasks", "task_id")
        return ScopedWork(items, scopes)

    def dreaming(self):
        from .support_api import SupportAPI
        from .work_scopes import domain_scopes
        items, scopes = [], {}
        if self.app.universe_executable and self.app.has_domain("dreaming"):
            dreaming = SupportAPI(self.app).dreaming()
            items = [("dreaming", ident) for ident in dreaming.pending_ids()]
            items.extend(("dreaming_files", ident) for ident in dreaming.pending_file_exports())
            scopes = domain_scopes(dreaming, items, "dreaming_jobs", "job_id")
            for scope in dreaming.automatic_pending():
                key = ("dreaming_auto", json.dumps(scope, sort_keys=True))
                items.append(key)
                scopes[key] = scope
        return ScopedWork(items, scopes)

    def context(self):
        from .context_recovery import ContextRecovery
        if not self.app.universe_executable:
            return ScopedWork([], {})
        with self.app.service() as service:
            return self._research(service, (("context", ident) for ident in ContextRecovery(self.app, service).pending_ids()))

    def capture(self):
        from .capture import pending_sessions, pending_backfill, pending_dialogue_sessions
        from .long_memory_access import pending_capture
        if not self.app.universe_executable:
            return ScopedWork([], {})
        with self.app.service() as service:
            items = [("memory", ident) for ident in pending_sessions(service)]
            items.extend(("dialogue_capture", ident) for ident in pending_dialogue_sessions(service))
            if pending_backfill(service):
                items.append(("memory_index", "dreaming"))
            items.extend(("history_capture", ident) for ident in pending_capture(service))
            return self._research(service, items)

    def long_memory(self):
        from .long_memory_access import owner
        from .work_scopes import domain_scopes
        items, scopes = [], {}
        if self.app.universe_executable and self.app.has_domain("long_memory"):
            history = owner(self.app)
            items = [("history_job", ident) for ident in history.pending_ids()]
            scopes = domain_scopes(history, items, "long_memory_jobs", "job_id")
            with self.app.service() as service:
                pending = []
                for ident in history.due_sessions():
                    session = service.store.require("research_sessions", ident)
                    if not session["paused"] and not session["cancelled"]:
                        pending.append(("history_admit", ident))
                sessions = self._research(service, pending)
                items.extend(sessions.items)
                scopes.update(sessions.scopes)
        return ScopedWork(items, scopes)

    def knowledge(self):
        from .knowledge import KnowledgeService
        from .knowledge.demand import KnowledgeDemand
        from .support_api import SupportAPI
        work, scopes = [], {}
        demand = KnowledgeDemand()
        demanded = set()
        active, retained = self.work_snapshot()
        if self.app.universe_executable and self.app.has_domain("knowledge"):
            service = KnowledgeService(SupportAPI(self.app).universe(),
                                       state_path=self.app.db_target("knowledge"), gateway=self.app.gateway)
            try:
                if callable(getattr(self.app.gateway, "pending_tools", None)):
                    with self.app.service() as research:
                        demand = self.knowledge_demand.pending(research, service, self.app.gateway)
                work = self.knowledge_work.pending(service, scopes=scopes,
                                                  active=active, retained=retained)
                work.extend(key for key in demand.items if key not in active and key not in work)
                acquisitions = (self.acquisitions.pending(service, preferred=demand.acquisitions)
                                if demand.acquisitions else self.acquisitions.pending(service))
                work.extend(acquisitions)
                demanded.update(demand.items)
                for key in acquisitions:
                    request = json.loads(key[1])
                    if (request["operation_id"], request["scope"]) in demand.acquisitions:
                        demanded.add(key)
                scopes.update(demand.scopes)
            finally:
                service.close()
        return KnowledgeWork(work, scopes, retained, demanded)

    def knowledge_files(self):
        from contextlib import closing
        from .support_api import SupportAPI
        if (self.app.universe_executable and callable(getattr(self.app.gateway, "observe_files", None))):
            if callable(getattr(self.app.gateway, "file_page", None)):
                yield "knowledge_files", "registered"
                return
            if not self.app.has_domain("knowledge"):
                return
            with closing(SupportAPI(self.app).knowledge()) as service:
                if service.db.execute("SELECT 1 FROM knowledge_document_files LIMIT 1").fetchone():
                    yield "knowledge_files", "registered"
