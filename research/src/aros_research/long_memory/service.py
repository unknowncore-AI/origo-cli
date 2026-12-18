"""Navigator generation and explicit historical review on the shared Harness."""
from __future__ import annotations

import json
from contextlib import nullcontext
from uuid import uuid4

from aros_research.database import connect
from aros_research.ttcs._runs import Conflict, NotReady, RunBindings, digest, encode, project_run, transaction
from .batching import BatchedMemory, model_for
from .observations import PendingRuns
from .prompts import MODULES, SOURCE, system_prompt
from .state import LongMemoryState, initialize
from .agent import TASK_GUIDANCE, work_directory


class LongMemoryService(BatchedMemory, LongMemoryState):
    """Own interpretations/coverage, not Session Steps or model execution.

    publisher uses the existing read/publish_text Universe adapter contract.
    The existing worker calls due_sessions/tick and pending_ids/sync/publish.
    """

    def __init__(self, db_path, gateway, publisher, *, token_counter=None, on_run_prepared=None, child_work=None,
                 publication_guard=None, child_work_view=None):
        self.path, self.publisher, self.count = db_path, publisher, token_counter
        self.on_run_prepared = on_run_prepared
        self.child_work = child_work
        self.child_work_view = child_work_view
        self.publication_guard = publication_guard or (lambda session_id: nullcontext())
        from .inputs import MemoryBindings
        self.runs = MemoryBindings(db_path, gateway, before_create=self._register_run)
        self.pending_runs = PendingRuns(self.runs)
        db = connect(db_path)
        try:
            initialize(db)
        finally:
            db.close()

    def _register_run(self, owner, branch_id, spec):
        ensure = getattr(self.runs.gateway, "ensure_directory", None)
        if ensure:
            ensure(spec["working_directory"])
        if self.on_run_prepared is not None:
            self.on_run_prepared(spec, "Memory/Navigator")

    def tick(self, session_id, *, force=False, parent=None):
        from .children import freeze_parent
        parent = freeze_parent(session_id, parent)
        plan = self.plan(session_id, force=force)
        if plan.get("revision_pending"):
            return None
        if plan["status"] in {"active", "blocked"}:
            if parent is not None and self._job(plan["job_id"])["request"]["plan"].get("parent") != parent:
                raise Conflict("The active Memory task already has a different parent")
            return self.get(plan["job_id"])
        if plan["status"] != "ready":
            return None
        if parent is not None:
            plan["parent"] = parent
            plan["job_id"] = "long-memory-" + digest({key: value for key, value in plan.items() if key != "job_id"})
        return self._start(plan)

    def submit_review(self, job_id, session_id, *, question, source_refs, parent=None):
        """Explicit Prospector-style reading; never background research admission."""
        if not job_id.strip() or not question.strip() or not source_refs:
            raise ValueError("An explicit job, question and selected source versions are required")
        if len({ref["version_id"] for ref in source_refs}) != len(source_refs):
            raise ValueError("Select each source version once")
        state = self._session(session_id)
        from .children import freeze_parent
        parent = freeze_parent(session_id, parent)
        coverage = [self.read_source(session_id, ref)["coverage"] for ref in source_refs]
        return self._start({"job_id": job_id, "session_id": session_id, "kind": "review", "question": question,
            "revision": state["revision"], "source_revision": state["source_revision"], "coverage": coverage,
            "coverage_sha256": digest(coverage), "source_refs": list(source_refs), "raw_refs": list(source_refs),
            "anchor_job": None, "status": "ready", **({"parent": parent} if parent is not None else {})})

    def _start(self, plan):
        state = self._session(plan["session_id"])
        config, kind, job_id = state["config"], plan["kind"], plan["job_id"]
        intent = {"plan": plan, "scope": state["scope"], "goal": state["goal"], "config": config,
                  "source_refs": plan["source_refs"], "prompt_source": SOURCE}
        if self.child_work is not None:
            intent["child_work_required"] = True
        identity = {key: value for key, value in intent.items() if key != "child_work_required"}
        owner = "long-memory:" + job_id
        with transaction(self.path) as db:
            existing = db.execute("SELECT request FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
        if existing:
            old = json.loads(existing["request"])
            if {key: value for key, value in old.items() if key not in {"base_ref", "capacities", "batching", "child_work_required"}} != identity:
                raise Conflict("The job identity already names different memory inputs")
            self.runs.flush(owner)
            return self.get(job_id)
        self._check_allowance(state["scope"], config, plan["session_id"])
        object_id = "long-memory-" + digest([state["scope"], plan["session_id"], kind, job_id if kind == "review" else None])
        try:
            current = self.publisher.read({"object_id": object_id, "scope": state["scope"]})
        except KeyError:
            current = None
        request = {**intent, "base_ref": current["ref"] if current else None}
        batches = self._batch_layout(request)
        prepared = []
        for module in (("review",) if kind == "review" else MODULES):
            first = next(row for row in batches if row["module"] == module)
            body = self._input_body(request, first)
            prepared.append((first["batch_id"], self._run_spec(request, module, body, first["output_limit"], first["stage"])))
        with transaction(self.path, write=True, owner=("long-memory-session", plan["session_id"])) as db:
            existing = db.execute("SELECT request FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
            if existing:
                old = json.loads(existing["request"])
                if {key: value for key, value in old.items() if key not in {"base_ref", "capacities", "batching", "child_work_required"}} != identity:
                    raise Conflict("The job identity already names different memory inputs")
            else:
                live = db.execute("SELECT * FROM long_memory_sessions WHERE session_id=:session", {"session": plan["session_id"]}).fetchone()
                if (live["revision"] != plan["revision"] or (kind != "review" and
                        (not live["enabled"] or live["source_revision"] != plan["source_revision"] or live["active_job"]))):
                    raise Conflict("Saved inputs or admission changed; read the next plan")
                db.execute("""INSERT INTO long_memory_jobs(job_id,session_id,kind,source_revision,request,status)
                    VALUES(:job,:session,:kind,:revision,:request,'running')""",
                    {"job": job_id, "session": plan["session_id"], "kind": kind,
                     "revision": plan["source_revision"], "request": encode(request)})
                if kind != "review":
                    db.execute("UPDATE long_memory_sessions SET active_job=:job WHERE session_id=:session",
                               {"job": job_id, "session": plan["session_id"]})
                self._save_batches(db, job_id, batches)
                for branch, spec in prepared:
                    RunBindings.reserve(db, owner, branch, spec)
                    if batches:
                        db.execute("UPDATE long_memory_batches SET branch_id=:branch WHERE job_id=:job AND batch_id=:branch",
                                   {"branch": branch, "job": job_id})
        self.runs.flush(owner)
        return self.get(job_id)

    def _run_spec(self, request, module, body, output_limit, stage="direct"):
        from .children import task_domain
        from .model_view import sources, task
        config, plan = request["config"], request["plan"]
        run_id = "long-memory-" + uuid4().hex
        directory = work_directory(config, module)
        spec = {"run_id": run_id, "scope": request["scope"],
                "domain": task_domain(plan["session_id"], "long-memory:" + plan["job_id"], plan.get("parent")),
                "model": model_for(config, plan["kind"], module), "fallback_models": config["fallback_models"],
                "tools": config.get("tools", []), "external_tools": config.get("external_tools", []),
                "budget": config["budget"], "budget_group_id": config["budget_group_id"],
                "workspace_root": config["workspace_root"], "working_directory": directory,
                "messages": [
                    {"message_id": run_id + ":role", "role": "system", "content": [{"type": "text",
                        "text": system_prompt(plan["kind"], module, output_limit, stage, tools=config.get("tools")) +
                            ("\n\n" + TASK_GUIDANCE if config.get("tools") else "")}]},
                    {"message_id": run_id + ":task", "role": "user", "content": [{"type": "text", "text": encode(task(body))}]},
                    {"message_id": run_id + ":sources", "role": "user", "content": [{"type": "text", "text": encode(sources(body))}]},
                ]}
        for key in ("context_policy", "write_scope"):
            if key in config:
                spec[key] = config[key]
        if config.get("tools") and config.get("memory_directory"):
            spec["write_scope"] = {"roots": [directory]}
        from .inputs import append
        return append(self, spec, plan["job_id"])

    def source_messages(self, run_id):
        """Declared derived inputs for this batch's retained native ancestry."""
        from .agent import declared_source
        binding = self.task_binding(run_id)
        declarations = []
        with transaction(self.path) as db:
            for ident in binding["run_ids"]:
                row = db.execute("SELECT spec FROM auxiliary_runs WHERE owner=:owner AND run_id=:run",
                                 {"owner": "long-memory:" + binding["job_id"], "run": ident}).fetchone()
                declarations.extend(message for message in json.loads(row["spec"])["messages"]
                                    if declared_source(message, ident))
        return declarations

    def task_binding(self, run_id):
        """Resolve an original or successor Run to its exact logical batch."""
        from aros_research.storage.sql import json_text
        from .child_view import batch_for
        with transaction(self.path) as db:
            domain = json_text(db.dialect, "control_data", "spec", "domain")
            run = db.execute(f"SELECT owner,branch_id,{domain} AS domain FROM auxiliary_runs WHERE run_id=:run",
                             {"run": run_id}).fetchone()
            if run is None or not run["owner"].startswith("long-memory:"):
                raise KeyError(run_id)
            job_id = run["owner"][len("long-memory:"):]
            batches = db.execute("SELECT batch_id,branch_id,module FROM long_memory_batches WHERE job_id=:job",
                                 {"job": job_id}).fetchall()
            batch = batch_for(run["branch_id"], batches)
            if batch is None:
                raise KeyError(run_id)
            attempts = db.execute("SELECT run_id,branch_id FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid",
                                  {"owner": run["owner"]}).fetchall()
        job = self._job(job_id)
        run_ids = [item["run_id"] for item in attempts if batch_for(item["branch_id"], batches) == batch]
        current = next(item["run_id"] for item in attempts if item["branch_id"] == batch["branch_id"])
        return {"owner": "long_memory", "job_id": job_id, "session_id": job["session_id"],
                "batch_id": batch["batch_id"], "domain": json.loads(run["domain"]),
                "parent": job["request"]["plan"].get("parent"), "current_run_id": current, "run_ids": run_ids}

    def _child_state(self, job, snapshot):
        from .children import inspect_children
        if self.child_work is None and not job["request"].get("child_work_required"):
            return {"pending": [], "messages": []}
        return inspect_children(self.child_work, self.task_binding(snapshot["spec"]["run_id"]), snapshot,
                                required=job["request"].get("child_work_required", False))

    def get(self, job_id, *, child_after=None, child_limit=100):
        job = self._job(job_id)
        return self._view(job, self.runs.rows("long-memory:" + job_id), complete=True,
                          child_after=child_after, child_limit=child_limit)

    def run_snapshot(self, job_id, run_id, *, db=None):
        """Read a saved native receipt without refreshing the Run or its events."""
        if db is None:
            with transaction(self.path) as db:
                return self.run_snapshot(job_id, run_id, db=db)
        row = db.execute("SELECT snapshot FROM auxiliary_runs WHERE owner=:owner AND run_id=:run",
                         {"owner": "long-memory:" + job_id, "run": run_id}).fetchone()
        if row is None:
            raise KeyError(run_id)
        return json.loads(row["snapshot"]) if row["snapshot"] else None

    def _view(self, job, rows, *, complete, child_after=None, child_limit=100):
        view = {"job_id": job["job_id"], "session_id": job["session_id"], "kind": job["kind"], "status": job["status"],
                "source_revision": job["source_revision"], "plan": job["request"]["plan"],
                "branches": [{"module": row["branch_id"].split(":", 1)[0], "branch_id": row["branch_id"],
                              **project_run(row), **({"snapshot": json.loads(row["snapshot"]) if row["snapshot"] else None}
                                                    if not complete else {})}
                             for row in rows], "branches_complete": complete,
                "outputs": job["outputs"], "errors": job["errors"], "publication_ref": job["publication_ref"],
                "capacities": job["request"].get("capacities", {}), "batching": job["request"].get("batching")}
        view["errors"] = {**view["errors"], **{branch["branch_id"]: branch["error"]
            for branch in view["branches"] if branch.get("error") and branch.get("waiting_reason") == "external_tools"}}
        if not complete or self.child_work_view is None:
            return view
        from .child_view import attach, batch_for
        from ..storage.sql import json_text
        with transaction(self.path) as db:
            domain = json_text(db.dialect, "control_data", "spec", "domain")
            attempts = db.execute(f"SELECT run_id,branch_id,{domain} AS domain FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid",
                                  {"owner": "long-memory:" + job["job_id"]}).fetchall()
            batches = db.execute("SELECT batch_id,branch_id,module,split FROM long_memory_batches WHERE job_id=:job",
                                 {"job": job["job_id"]}).fetchall()
        current = {batch["branch_id"] for batch in batches if not batch["split"]}
        reason = next((branch["waiting_reason"] for branch in view["branches"] if branch["branch_id"] in current
                       and branch.get("waiting_reason") and branch["status"] in {"waiting", "paused"}), None)
        if reason and job["status"] in {"running", "paused"}:
            view["waiting_reason"] = reason
        binding = {"owner": "long_memory", "job_id": job["job_id"], "session_id": job["session_id"],
                   "child_after": child_after, "child_limit": child_limit,
                   "domain": json.loads(attempts[0]["domain"]) if attempts else None,
                   "scope": job["request"]["scope"], "run_ids": [row["run_id"] for row in attempts],
                   "batch_ids": {row["run_id"]: (batch_for(row["branch_id"], batches) or {}).get("batch_id")
                                 for row in attempts}}
        return attach(view, self.child_work_view(binding))

    def _poll_view(self, job_id, observed=()):
        owner = "long-memory:" + job_id
        rows = {row["branch_id"]: row for row in self.pending_runs.rows(owner)}
        with transaction(self.path) as db:
            for branch in set(observed) - rows.keys():
                row = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner AND branch_id=:branch",
                                 {"owner": owner, "branch": branch}).fetchone()
                if row is not None:
                    rows[branch] = dict(row)
        return self._view(self._job(job_id), list(rows.values()), complete=False)

    def _validate_output(self, job, run):
        text = "\n".join(block["text"] for block in run["content"] if block.get("type") == "text").strip()
        if not text:
            raise ValueError("A complete memory module needs nonempty text")
        plan = job["request"]["plan"]
        count = self.count(text) if self.count else None
        return {"text": text, "coverage_sha256": plan["coverage_sha256"], "coverage_count": len(plan["coverage"]),
                "run_id": run["run_id"], "token_count": count}

    def sync(self, job_id):
        self.runs.flush("long-memory:" + job_id)
        job = self._job(job_id)
        if job["status"] != "running":
            return self._poll_view(job_id)
        self._ensure_batches(job)
        return self._sync_batches(job_id)

    def _bundle(self, job):
        plan = job["request"]["plan"]
        texts = {key: value["text"] for key, value in job["outputs"].items()}
        result = {"schema": "research-long-memory.v1", "session_id": job["session_id"], "status": "published",
                  "coverage": plan["coverage"], "coverage_sha256": plan["coverage_sha256"]}
        if job["kind"] == "review":
            result.update(question=plan["question"], answer=texts["review"])
        else:
            anchor = self._job(plan["anchor_job"]) if plan["anchor_job"] else None
            result["dense"] = texts if job["kind"] == "dense" else {
                key: value["text"] for key, value in anchor["outputs"].items()} if anchor else {}
            if anchor:
                result["dense_ref"] = anchor["publication_ref"]
            result["sparse"] = texts if job["kind"] == "sparse" else {}
        if plan.get("authored_revision"):
            from .revisions import read
            authored = read(self, job["session_id"], plan["authored_revision"])
            result.update(authored_revision=authored["revision"], authored_ref=authored["ref"])
        return result

    def publish(self, job_id):
        job = self._job(job_id)
        if job["status"] == "published":
            return self.get(job_id)
        if job["status"] not in {"ready", "publishing"}:
            raise NotReady("All complete modules are required before advancing history coverage")
        if not job["publication_request"]:
            with self.publication_guard(job["session_id"]) as check:
                waiting = self._admit_publication(job_id, check=check)
            if waiting is not None:
                return waiting
        publication = self._job(job_id)["publication_request"]
        if publication is None:
            raise NotReady("The memory job was controlled before publication admission")
        try:
            ref = self.publisher.publish_text(**publication)
        except Conflict as exc:
            with self._write_job(job_id) as db:
                db.execute("UPDATE long_memory_jobs SET status='conflict',errors=:errors WHERE job_id=:job",
                           {"errors": encode({"publication": str(exc)}), "job": job_id})
            raise
        if ref.get("object_id") != publication["object_id"] or not ref.get("version_id"):
            raise ValueError("Universe returned a different memory publication")
        with self._write_job(job_id) as db:
            current = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
            if current["status"] != "published":
                db.execute("UPDATE long_memory_jobs SET status='published',publication_ref=:ref WHERE job_id=:job", {"ref": encode(ref), "job": job_id})
                if job["kind"] in {"dense", "sparse"}:
                    column = "dense_job" if job["kind"] == "dense" else "sparse_job"
                    db.execute(f"UPDATE long_memory_sessions SET {column}=:job,published_job=:job,active_job=NULL WHERE session_id=:session",
                               {"job": job_id, "session": job["session_id"]})
                    if job["kind"] == "dense":
                        db.execute("UPDATE long_memory_sessions SET dense_invalid=0 WHERE session_id=:session AND source_revision=:revision",
                                   {"session": job["session_id"], "revision": job["source_revision"]})
        return self.get(job_id)

    def _admit_publication(self, job_id, *, check=None):
        job = self._job(job_id)
        if job["status"] == "published":
            return self.get(job_id)
        if job["publication_request"]:
            return None
        if job["status"] != "ready":
            return self.get(job_id)
        if self.child_work is not None or job["request"].get("child_work_required"):
            bindings = {row["branch_id"]: row for row in self.runs.rows("long-memory:" + job_id)}
            for batch in self._batch_rows(job_id, metadata_only=True):
                if batch["split"] or not batch["branch_id"]:
                    continue
                binding = bindings[batch["branch_id"]]
                state = self._child_state(job, json.loads(binding["snapshot"]))
                if state["pending"] or state["messages"] or state.get("initial_job_deliveries"):
                    reopened = False
                    with self._write_job(job_id) as db:
                        if check is not None:
                            check()
                        current = db.execute("SELECT branch_id FROM long_memory_batches WHERE job_id=:job AND batch_id=:batch",
                                             {"job": job_id, "batch": batch["batch_id"]}).fetchone()
                        if current["branch_id"] == batch["branch_id"]:
                            reopened = self._invalidate_batches(db, job_id, [batch["batch_id"]])
                    view = self.get(job_id)
                    return ({**view, "waiting_reason": "child_work", "child_work": state}
                            if reopened and self.child_work_view is None else view)
        if not job["publication_request"]:
            request = job["request"]
            sources = list(request["source_refs"])
            if request["plan"]["anchor_job"]:
                sources.append({"kind": "dense_anchor", "ref": self._job(request["plan"]["anchor_job"])["publication_ref"]})
            if request["plan"].get("authored_revision"):
                from .revisions import read
                sources.append(read(self, job["session_id"], request["plan"]["authored_revision"])["ref"])
            publication = {"scope": request["scope"], "kind": "memory_reading" if job["kind"] == "review" else "history_memory",
                "title": f"{job['session_id']} {job['kind']} memory", "text": encode(self._bundle(job)), "sources": sources,
                "object_id": "long-memory-" + digest([request["scope"], job["session_id"], job["kind"], job_id if job["kind"] == "review" else None]),
                "base_version": request["base_ref"]["version_id"] if request["base_ref"] else None,
                "operation_id": "long-memory-publish:" + job_id}
            with self._write_job(job_id) as db:
                if check is not None:
                    check()
                current = db.execute("SELECT status,outputs,publication_request FROM long_memory_jobs WHERE job_id=:job",
                                     {"job": job_id}).fetchone()
                permitted = bool(current["publication_request"])
                if not permitted and current["status"] == "ready" and json.loads(current["outputs"]) == job["outputs"]:
                    from .revisions import guard
                    permitted = not self._invalidate_input_outputs(db, job_id, job["outputs"]) and guard(self, job, db)
                if permitted and not current["publication_request"]:
                    db.execute("UPDATE long_memory_jobs SET publication_request=:request,status='publishing' WHERE job_id=:job AND status='ready'",
                               {"request": encode(publication), "job": job_id})
            if not permitted:
                return self.get(job_id)

    def context(self, session_id):
        """Exact B4 published_memory payload; no draft or inferred covers range."""
        state = self._session(session_id)
        if not state["published_job"]:
            return None
        job = self._job(state["published_job"])
        from .revisions import context
        return context(self, state, {**json.loads(job["publication_request"]["text"]), "ref": job["publication_ref"]})

    def revise(self, session_id, *, expected_ref, modules, command_id, source):
        from .revisions import revise
        return revise(self, session_id, expected_ref=expected_ref, modules=modules, command_id=command_id, source=source)

    def input(self, job_id, message, command_id, *, source):
        from .inputs import submit
        return submit(self, job_id, message, command_id, source=source)

    def select_memory(self, session_id, *, task, limit=6, max_tokens=4096, exclude_sources=(), history_state=None):
        """Task-relevant original readings plus the unchanged published bundle."""
        from .retrieval import select_memory
        return select_memory(self, session_id, task=task, limit=limit,
                             max_tokens=max_tokens, exclude_sources=exclude_sources, history_state=history_state)

    def pending_ids(self):
        with transaction(self.path) as db:
            return [row[0] for row in db.execute("""SELECT job_id FROM long_memory_jobs j
                WHERE status IN ('running','ready','publishing') OR EXISTS(
                    SELECT 1 FROM auxiliary_commands c WHERE c.owner='long-memory:'||j.job_id AND c.delivered=0)
                OR EXISTS(SELECT 1 FROM long_memory_revisions r WHERE r.base_job=j.job_id AND r.status='publishing')
                ORDER BY rowid""")]

    def retry(self, job_id, command_id):
        """Explicitly replace failed module Runs; keep successful modules intact.

        This is not provider retry or an automatic failure loop. The same frozen
        inputs, selected model and cumulative allowance remain in force.
        """
        if not command_id.strip():
            raise ValueError("An explicit retry command identity is required")
        self._ensure_batches(self._job(job_id))
        return self._retry_batches(job_id, command_id)

    def control(self, job_id, operation, command_id):
        if operation not in {"pause", "resume", "cancel"}:
            raise ValueError("Use pause, resume or cancel")
        owner = "long-memory:" + job_id
        with self._write_job(job_id) as db:
            job = db.execute("SELECT * FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
            if job is None:
                raise KeyError(job_id)
            if job["status"] == "publishing":
                raise Conflict("Recover the publication receipt before changing control")
            if job["status"] == "published":
                return self.get(job_id)
            rows = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid", {"owner": owner}).fetchall()
            repeated = db.execute("SELECT operation FROM auxiliary_commands WHERE command_id=:command",
                                  {"command": "aux-" + digest([owner, rows[0]["branch_id"], command_id])}).fetchone()
            if repeated and repeated["operation"] != operation:
                raise Conflict("The control identity already names another operation")
            if not repeated:
                for row in rows:
                    RunBindings.enqueue(db, owner, row["branch_id"], operation, {}, command_id)
                complete = len(json.loads(job["outputs"])) == (1 if job["kind"] == "review" else len(MODULES))
                status = {"pause": "paused", "cancel": "cancelled", "resume": "ready" if complete else "running"}[operation]
                db.execute("UPDATE long_memory_jobs SET status=:status WHERE job_id=:job", {"status": status, "job": job_id})
        self.runs.flush(owner)
        return self.sync(job_id)

    def recover(self):
        return [self.publish(job_id) if self._job(job_id)["status"] == "publishing" else self.sync(job_id)
                for job_id in self.pending_ids()]
