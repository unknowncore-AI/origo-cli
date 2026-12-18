from __future__ import annotations

import json
from pathlib import Path
from typing import TYPE_CHECKING, Callable, Protocol, Sequence
from uuid import uuid4

from aros_research.database import connect, migrate, transaction
from aros_research.harness import RunGateway
from aros_research.storage.heads import HEADS
from aros_research.storage.sql import json_array_length, json_text
from aros_research.ttcs._runs import Conflict, NotReady, RunBindings, digest, encode, project_run
from .automatic import AutomaticDreaming
from .sources import SourceCut, _new_cuts, _scope, _source_scopes, _validate_cut

if TYPE_CHECKING:
    from aros_protocol import Message, ModelConfig, RunBudget, Scope, ToolResult, ToolSpec


class UniversePublisher(Protocol):
    """The adapter owns objects. Publication is idempotent and compare-and-set.

    read({object_id, scope}) reads the latest version; a version_id pins a read. It
    returns {ref: {object_id, version_id, ...}, text: str}, or raises KeyError.
    publish_text returns that object's ref. A stale base raises Conflict.
    An operation_id retry returns its original ref even after a newer edit.
    """

    def read(self, ref: dict) -> dict: ...

    def context_candidates(self, scope: dict, task: str, *, limit: int = 20) -> list[dict]: ...

    def read_context(self, ref: dict, *, scope: dict, max_bytes: int = 65536,
                     size_bytes: int | None = None) -> dict: ...

    def publish_text(self, *, scope: dict, kind: str, title: str, text: str,
                     sources: list[dict], object_id: str | None = None,
                     base_version: str | None = None, operation_id: str) -> dict: ...


SYSTEM = """You maintain scoped research understanding, memory and transferable methods.
Help future research learn from what has already happened. Start with the supplied
new material and existing understanding: what changes a conclusion, improves a
method, explains a failed route, or connects questions across research?

Read the relevant original sources when their reasoning or conditions matter.
Compare new experience with related retained topics. Combine repeated insights,
correct mistaken interpretations, and keep meaningful disagreements and open
questions with the reasons they remain open. Separate an observed result from an
explanation, a promising idea, or work that still needs to be done. Retain what
changes future judgment; omit operation logs, repeated background and self-praise.

Organize useful understanding by subject and research question in Universe/topics.
Use the existing knowledge query/read/save tools to find and improve a topic,
including its methods, lessons, applicable conditions and source references.
Reuse the existing document when extending the same idea. Connect related topics
instead of copying them into several folders. Split a topic only when it becomes
easier to find and use. Source material remains in its original research location.

Universe/buffer can hold a candidate thought that needs further attention;
Universe/filter can hold a comparison or correction while it is being worked out.
Use these areas only when intermediate files help. A small change can go straight
into its existing topic. Universe/dreaming retains the continuing user/project
mind and this task's work. file_locations supplies paths from your working
directory for file tools, Shell and Python, including the short Universe guide.

Write clear, connected explanations for a researcher, using the language of the
source and current request. State the insight, why it holds and when it is useful.
Keep enough detail to reconsider it. Preserve project attribution and conditions;
carry transferable insights into the user mind without turning a project's
choices into instructions for other projects. Memory informs the current research
goal and human conversation. This task organizes experience; proposed experiments
and changes to research direction remain proposals for that conversation.

Return exactly one JSON object with string fields `summary` and `working_memory`.
summary is the complete concise account for future research: the useful current
understanding, its conditions and references to relevant sources or topics.
working_memory is the complete continuing understanding, including unresolved
thoughts, comparisons and details needed for the next round. Integrate previous
understanding with the new contribution rather than returning only a change log.
The summary token target guides selection, not truncation. Details can remain in
their topic or source and be read when needed; do not fill space merely to meet a
target. If the new sources add nothing useful, preserve the current understanding.
"""

def _owners(scope_key, topic, job_id, *, automatic=False):
    owners = [("dreaming-topic", digest([scope_key, topic])), ("dreaming-job", job_id)]
    if automatic:
        owners.append(("dreaming-policy", scope_key))
    return owners


class DreamingService(AutomaticDreaming):
    def __init__(self, db_path: str | Path, gateway: RunGateway, publisher: UniversePublisher,
                 *, token_counter: Callable[[str], int] | None = None, file_publisher=None):
        self.path, self.publisher = db_path, publisher
        self.file_publisher = file_publisher
        self.runs = RunBindings(db_path, gateway, before_create=self._prepare_budget)
        self.count = token_counter
        self.measure = "tokens" if token_counter else "unknown"
        db = connect(db_path)
        try:
            migrate(db, HEADS["dreaming"])
        finally:
            db.close()
        from .recovery import DreamingRecovery
        self.recovery = DreamingRecovery(self)

    def _current(self, object_id: str, scope: dict) -> dict | None:
        try:
            publication = self.publisher.read({"object_id": object_id, "scope": scope})
        except KeyError:
            return None
        if publication["ref"]["object_id"] != object_id or not publication["ref"].get("version_id"):
            raise ValueError("Universe returned an invalid object/version reference")
        if not isinstance(publication["text"], str):
            raise ValueError("Universe publication is not text")
        return publication

    def submit(self, job_id: str, *, topic: str, scope: Scope, source_cuts: Sequence[SourceCut],
               question: str, model: ModelConfig, tools: Sequence[ToolSpec], budget: RunBudget,
               workspace_root: str, external_tools: Sequence[str] = (),
               budget_group_id: str | None = None, fallback_models: Sequence[ModelConfig] = (),
               working_directory: str | None = None,
               _automatic: dict | None = None) -> dict:
        scope = _scope(scope)
        if not job_id.strip() or not topic.strip() or not question.strip() or not source_cuts:
            raise ValueError("job_id, topic, question and committed source cuts are required")
        cuts = [_validate_cut(cut) for cut in source_cuts]
        for cut in cuts:
            _source_scopes(cut, scope)
        if len({cut["source_id"] for cut in cuts}) != len(cuts):
            raise ValueError("a source may appear only once in a SourceCut batch")
        names = {tool["name"] for tool in tools}
        if any(not isinstance(name, str) or name not in names for name in external_tools):
            raise ValueError("external_tools contains names only, each declared in tools")
        request = {"topic": topic, "scope": scope, "source_cuts": cuts, "question": question,
                   "model": model, "tools": list(tools), "budget": budget,
                   "workspace_root": workspace_root, "external_tools": list(external_tools)}
        if budget_group_id is not None:
            request["budget_group_id"] = budget_group_id
        if fallback_models:
            request["fallback_models"] = list(fallback_models)
        if working_directory is not None:
            request["working_directory"] = working_directory
        if _automatic is not None:
            request["automatic"] = _automatic
        scope_key = digest(scope)
        object_id = "dreaming-" + digest([scope, topic])
        owner = "dreaming:" + job_id
        keys = {"scope_key": scope_key, "topic": topic, "job_id": job_id}
        with transaction(self.path) as db:
            old = db.execute("SELECT request FROM dreaming_jobs WHERE job_id=:job_id", keys).fetchone()
            state = db.execute("SELECT covered,active_job FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic", keys).fetchone()
        if old:
            if old["request"] != encode(request):
                raise Conflict("job_id already identifies a different Dreaming request")
            self.runs.flush(owner)
            return self._project_trace(job_id)
        if state and state["active_job"]:
            raise Conflict(f"topic already has unfinished job {state['active_job']}")
        directory = self.file_publisher.prepare(scope, workspace_root) if self.file_publisher else "."
        source_materials = {}
        for cut in _new_cuts(cuts, json.loads(state["covered"]) if state else {}):
            for ref in cut["refs"]:
                key = encode(ref)
                if key in source_materials:
                    continue
                material = self.publisher.read({**ref, "scope": ref.get("scope", scope)})
                if any(material["ref"].get(field) != ref[field] for field in ("object_id", "version_id")):
                    raise Conflict("source read did not return the requested immutable version")
                if not isinstance(material.get("text"), str):
                    raise ValueError("Dreaming requires a readable text representation of each source")
                source_materials[key] = {"ref": ref, "text": material["text"]}
        current = self._current(object_id, scope)
        mature = []
        if _automatic is not None:
            with transaction(self.path) as db:
                topics = db.execute("SELECT topic,object_id FROM dreaming_topics WHERE scope_key=:scope_key AND topic!=:topic",
                                    keys).fetchall()
            for row in topics:
                publication = self._current(row["object_id"], scope)
                if publication:
                    mature.append({"topic": row["topic"], **publication})
        with transaction(self.path, write=True, owners=_owners(scope_key, topic, job_id, automatic=_automatic is not None)) as db:
            # A competing identical submit may have finished the outside read.
            old = db.execute("SELECT request FROM dreaming_jobs WHERE job_id=:job_id", keys).fetchone()
            if old:
                if old["request"] != encode(request):
                    raise Conflict("job_id already identifies a different Dreaming request")
            else:
                if _automatic is not None:
                    policy = db.execute("SELECT * FROM dreaming_automatic WHERE scope_key=:scope_key", keys).fetchone()
                    if (not policy or not policy["enabled"] or policy["revision"] != _automatic["revision"]
                            or policy["source_cursor"] != _automatic["after_source"]):
                        raise Conflict("automatic Dreaming admission changed before dispatch")
                db.execute("""INSERT INTO dreaming_topics(scope_key,topic,scope,object_id)
                    VALUES(:scope_key,:topic,:scope,:object_id) ON CONFLICT(scope_key,topic) DO NOTHING""",
                           {**keys, "scope": encode(scope), "object_id": object_id})
                state = db.execute("SELECT * FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic", keys).fetchone()
                if state["active_job"]:
                    raise Conflict(f"topic already has unfinished job {state['active_job']}")
                covered = json.loads(state["covered"])
                novel = _new_cuts(cuts, covered)
                status = "running" if novel else "no_changes"
                db.execute("""INSERT INTO dreaming_jobs(job_id,scope_key,topic,request,source_cuts,
                    base_ref,memory_revision,status,mature_refs)
                    VALUES(:job_id,:scope_key,:topic,:request,:cuts,:base,:revision,:status,:mature)""",
                           {**keys, "request": encode(request), "cuts": encode(novel),
                            "base": encode(current["ref"]) if current else None, "revision": state["memory_revision"],
                            "status": status, "mature": encode([
                                {"kind": "merged_memory", "topic": item["topic"], "ref": item["ref"], "scope": scope}
                                for item in mature])})
                if _automatic is not None:
                    db.execute("UPDATE dreaming_automatic SET last_job=:job_id WHERE scope_key=:scope_key", keys)
                    if not novel:
                        db.execute("UPDATE dreaming_automatic SET source_cursor=:through WHERE scope_key=:scope_key",
                                   {**keys, "through": _automatic["through_source"]})
                if novel:
                    db.execute("UPDATE dreaming_topics SET active_job=:job_id WHERE scope_key=:scope_key AND topic=:topic", keys)
                    limit = self._injection_limit(scope)
                    context = {"topic": topic, "scope": scope, "question": question, "source_cuts": novel,
                               "source_materials": [source_materials[key] for key in dict.fromkeys(encode(ref) for cut in novel for ref in cut["refs"])],
                               "working_memory": state["memory"], "memory_revision": state["memory_revision"],
                               "published": current, "covered_sources": covered,
                               "summary_target_tokens": limit - 200, "summary_injection_limit_tokens": limit,
                               "budget_measure": self.measure}
                    if _automatic is not None:
                        context["mature_publications"] = mature
                    self._reserve_run(db, owner, request, context, working_directory=directory)
        self.runs.flush(owner)
        return self._project_trace(job_id)

    @staticmethod
    def _reserve_run(db, owner, request, context, *, working_directory=None):
        from aros_research.context.measurement import needs_initial_refresh
        from aros_research.core.context_policy import DEFAULT
        from aros_research.knowledge.delegation import worker_tools
        from .materials import prepare
        tools = worker_tools(request["tools"])
        context = prepare(context, tools)
        directory = request.get("working_directory", working_directory or ".")
        from aros_research.workspace_layout import model_locations
        locations = model_locations(directory)
        context["file_locations"] = {key: value for key, value in locations.items()
                                     if key in {"working_directory", "research_root", "universe"} or key.startswith("universe_")}
        run_id = "dreaming-" + uuid4().hex
        spec = {key: request[key] for key in ("scope", "model", "tools", "budget", "workspace_root")}
        spec["tools"] = tools
        spec.update(run_id=run_id, domain={"kind": "research_task", "id": owner}, context_policy=dict(DEFAULT), messages=[
            {"message_id": run_id + ":role", "role": "system", "content": [{"type": "text", "text": SYSTEM}]},
            {"message_id": run_id + ":sources", "role": "user", "content": [{"type": "text", "text": encode(context)}]},
        ])
        for key in ("external_tools", "budget_group_id", "fallback_models", "working_directory"):
            if key in request and (request[key] or key in {"budget_group_id", "working_directory"}):
                spec[key] = request[key]
        spec["external_tools"] = list(dict.fromkeys([*spec.get("external_tools", []),
            *(tool["name"] for tool in tools if tool["name"] in {"knowledge", "read_source", "extensions", "ttcs"})]))
        if working_directory is not None and "working_directory" not in spec:
            spec["working_directory"] = working_directory
        RunBindings.reserve(db, owner, "main", spec, initial_context_refresh=needs_initial_refresh(spec))

    def _prepare_budget(self, owner, branch_id, spec):
        request = json.loads(self._job(owner.removeprefix("dreaming:"))["request"])
        migration = request.get("budget_migration")
        if branch_id.startswith("draft:"):
            correction = json.loads(spec["messages"][-1]["content"][0]["text"])
            if self.recovery._control(correction["job_id"])["operation"] in {"pause", "cancel"}:
                try:
                    self.runs.gateway.get(spec["run_id"])
                except Exception as error:
                    if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                        raise
                    raise NotReady("Draft continuation is held by its owning job") from None
            migration = correction.get("budget_migration")
        if migration is None:
            return
        actual = self.runs.gateway.get(migration["run_id"])["spec"]
        bound = actual.get("budget_group_id")
        if bound and bound != migration["group_id"]:
            raise Conflict("the original Run already belongs to another budget group")
        if not bound:
            try:
                self.runs.gateway.budget_group(migration["group_id"])
            except Exception as error:
                if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                    raise
                self.runs.gateway.update_budget_group(migration["group_id"], spec["scope"], migration["max_total_tokens"],
                    migration["command_id"] + ":create", expected_revision=0)
            self._automatic_budget(spec["scope"], spec)
            self.runs.gateway.bind_budget_group(migration["group_id"], [migration["run_id"]],
                migration["command_id"] + ":bind")
        self._automatic_budget(spec["scope"], spec)

    def refine(self, job_id: str, *, feedback: str, command_id: str, author: str = "human") -> dict:
        """Reconsider a publication under explicit feedback, without new coverage.

        A new ordinary Run uses the scope's selected configuration, or the
        original manual job's selection when no plan exists. Only its existing
        shared allowance funds this work. A manual Run-only allowance is first
        migrated with its original consumption; no spent token cap is renewed.
        """
        if any(not isinstance(value, str) or not value.strip() for value in (feedback, command_id, author)):
            raise ValueError("refine requires nonempty feedback, command_id and author")
        parent = self._job(job_id)
        previous = json.loads(parent["request"])
        scope, topic = previous["scope"], parent["topic"]
        ident = "dreaming-refine-" + digest([scope, command_id])
        owner = "dreaming:" + ident
        intent = {"parent_job_id": job_id, "command_id": command_id, "author": author, "text": feedback}
        keys = {"job_id": ident, "scope_key": parent["scope_key"], "topic": topic}

        def replay(row):
            if json.loads(row["request"]).get("owner_feedback") != intent:
                raise Conflict("refine command_id already identifies different feedback")

        with transaction(self.path) as db:
            old = db.execute("SELECT request FROM dreaming_jobs WHERE job_id=:job_id", keys).fetchone()
            state = db.execute("SELECT * FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic", keys).fetchone()
        if old:
            replay(old)
            self.runs.flush(owner)
            return self._project_trace(ident)
        if parent["status"] != "published":
            raise NotReady("refine requires a published Dreaming job")
        if state["active_job"]:
            raise Conflict(f"topic already has unfinished job {state['active_job']}")
        bindings = self.runs.rows("dreaming:" + job_id)
        binding = bindings[-1]
        actual = self.runs.gateway.get(binding["run_id"])["spec"]
        policy = self.automatic_config(scope)
        selected = policy["config"] if policy["config"] else actual
        group_id = selected.get("budget_group_id")
        migration = None
        root_job = previous.get("refinement_root_job_id", job_id)
        if not group_id:
            group_id = actual.get("budget_group_id")
        if not group_id:
            group_id = "dreaming-budget-" + digest([scope, root_job])
            migration = {"group_id": group_id, "run_id": binding["run_id"],
                         "max_total_tokens": actual["budget"].get("max_total_tokens"),
                         "command_id": group_id}
        if not all(selected.get(key) for key in ("model", "workspace_root")):
            raise NotReady("refine requires the scope's selected model and workspace")
        if migration is None:
            self._automatic_budget(scope, {"budget_group_id": group_id})
        limits = selected.get("budget", {})
        budget = {"max_turns": limits["max_turns"]} if "max_turns" in limits else {}
        request = {key: selected[key] for key in ("model", "workspace_root")}
        directory = selected.get("working_directory")
        if directory is None:
            directory = self.file_publisher.prepare(scope, selected["workspace_root"]) if self.file_publisher else "."
        request.update(scope=scope, topic=topic, question=previous["question"],
            source_cuts=json.loads(parent["source_cuts"]), owner_feedback=intent,
            configuration_revision=policy["revision"], budget=budget, budget_group_id=group_id,
            tools=selected.get("tools", []), external_tools=selected.get("external_tools", []),
            fallback_models=selected.get("fallback_models", []), working_directory=directory,
            refinement_root_job_id=root_job)
        if migration is not None:
            request["budget_migration"] = migration
        # Reuse the original admitted bytes, not mutable sources or old tool work.
        original_spec = json.loads(bindings[0]["spec"])
        frozen = next(item for item in original_spec["messages"] if item["message_id"] == bindings[0]["run_id"] + ":sources")
        original = json.loads(frozen["content"][0]["text"])
        current = self._current(state["object_id"], scope)
        if current is None:
            raise NotReady("the published Dreaming text is unavailable")
        with transaction(self.path, write=True, owners=_owners(parent["scope_key"], topic, ident, automatic=True)) as db:
            old = db.execute("SELECT request FROM dreaming_jobs WHERE job_id=:job_id", keys).fetchone()
            if old:
                replay(old)
            else:
                latest = db.execute("SELECT * FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic", keys).fetchone()
                config = db.execute("SELECT revision FROM dreaming_automatic WHERE scope_key=:scope_key", keys).fetchone()
                if (config["revision"] if config else 0) != policy["revision"]:
                    raise Conflict("Dreaming configuration changed before refinement admission")
                if latest["active_job"] or latest["memory_revision"] != state["memory_revision"]:
                    raise Conflict("Dreaming topic changed before refinement admission")
                base = encode(current["ref"])
                published = db.execute("""SELECT mature_refs FROM dreaming_jobs WHERE scope_key=:scope_key
                    AND topic=:topic AND publication_ref=:base AND status='published' ORDER BY rowid DESC LIMIT 1""",
                    {**keys, "base": base}).fetchone()
                mature = published["mature_refs"] if published else "[]"
                db.execute("""INSERT INTO dreaming_jobs(job_id,scope_key,topic,request,source_cuts,
                    base_ref,memory_revision,status,mature_refs)
                    VALUES(:job_id,:scope_key,:topic,:request,:cuts,:base,:revision,'running',:mature)""",
                    {**keys, "request": encode(request), "cuts": parent["source_cuts"], "base": base,
                     "revision": state["memory_revision"], "mature": mature})
                db.execute("UPDATE dreaming_topics SET active_job=:job_id WHERE scope_key=:scope_key AND topic=:topic", keys)
                limit = self._injection_limit(scope)
                context = {"topic": topic, "scope": scope, "question": previous["question"],
                    "source_cuts": request["source_cuts"], "source_materials": original["source_materials"],
                    "working_memory": state["memory"], "memory_revision": state["memory_revision"],
                    "published": current, "covered_sources": json.loads(state["covered"]),
                    "owner_feedback": intent, "original_publication_ref": json.loads(parent["publication_ref"]),
                    "task": "Refine the current complete publication and working memory using the owner's feedback. "
                            "Original research and tool actions are complete; do not repeat them. "
                            "Preserve newer understanding and conditions not changed by this feedback.",
                    "summary_target_tokens": limit - 200, "summary_injection_limit_tokens": limit,
                    "budget_measure": self.measure}
                self._reserve_run(db, owner, request, context)
        self.runs.flush(owner)
        return self._project_trace(ident)

    def _job(self, job_id: str) -> dict:
        with transaction(self.path) as db:
            row = db.execute("SELECT * FROM dreaming_jobs WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
        if row is None:
            raise KeyError(job_id)
        return dict(row)

    def get(self, job_id: str) -> dict:
        row = self._job(job_id)
        with transaction(self.path) as db:
            latest = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid DESC LIMIT 1",
                                {"owner": "dreaming:" + job_id}).fetchone()
        runs = [dict(latest)] if latest else []
        request = json.loads(row["request"])
        from .trace import runs as trace_runs
        trace = {"runs": trace_runs(self.path, job_id)}
        directory = json.loads(latest["spec"]).get("working_directory", ".") if latest else request.get("working_directory", ".")
        trace.update(self.file_publisher.locations(request["scope"], request["workspace_root"], job_id, directory)
                     if self.file_publisher else {"directory": None, "workspace": directory, "index_uri": None})
        run = project_run(runs[-1]) if runs else None
        tool_error = (run.get("error") if run and run.get("waiting_reason") == "external_tools" else None)
        return {"job_id": job_id, "topic": row["topic"], "scope": request["scope"],
                "question": request["question"], "source_cuts": json.loads(row["source_cuts"]),
                "status": row["status"], "run": run, "trace": trace,
                "draft": json.loads(row["draft"]) if row["draft"] else None,
                "draft_revision": row["draft_revision"], "memory_revision": row["memory_revision"],
                "base_ref": json.loads(row["base_ref"]) if row["base_ref"] else None,
                "mature_refs": json.loads(row["mature_refs"]),
                "publication_ref": json.loads(row["publication_ref"]) if row["publication_ref"] else None,
                "publication_files": json.loads(row["publication_files"]) if row["publication_files"] else None,
                "error": row["error"] or (tool_error["message"] if tool_error else None), "budget_measure": self.measure,
                "automatic": request.get("automatic"),
                "budget_group_id": json.loads(runs[-1]["spec"]).get("budget_group_id") if runs else request.get("budget_group_id"),
                "owner_feedback": request.get("owner_feedback"),
                "context_recovery": self.recovery.view(job_id, runs[-1]["run_id"] if runs else None)}

    def _project_trace(self, job_id, *, previous=None):
        job = self.get(job_id)
        run = job["run"]
        if (job["status"] == "running" and run and run.get("native_created") is False
                and run["status"] == "failed"):
            self._finish_without_publication(job_id, "failed", encode(run["error"]), source=job)
            job = self.get(job_id)
        if self.file_publisher:
            from .trace import index
            cursors = lambda value: [(run.get("run_id"), run.get("event_cursor"))
                                     for run in value["trace"]["runs"]]
            pending = getattr(self.file_publisher, "trace_pending", None)
            if (previous is not None and index(previous) == index(job) and cursors(previous) == cursors(job)
                    and not (pending and pending(job_id))):
                return job
            with transaction(self.path) as db:
                root = db.execute(f"SELECT {json_text(db.dialect, 'request', 'workspace_root')} FROM dreaming_jobs WHERE job_id=:id",
                                  {"id": job_id}).fetchone()[0]
            job["trace"].update(self.file_publisher.queue_trace(job, root))
        return job

    def pending_file_exports(self):
        return self.file_publisher.pending_ids() if self.file_publisher else []

    def export_files(self, job_id):
        job = self._project_trace(job_id)
        if self.file_publisher:
            self.file_publisher.flush_trace(job)
        return self.get(job_id)

    def list(self, *, scope: Scope, limit: int = 50, before: int | None = None, status: str | None = None) -> dict:
        scope = _scope(scope)
        if type(limit) is not int or not 1 <= limit <= 200 or (before is not None and (type(before) is not int or before < 1)):
            raise ValueError("Select a positive page cursor and a limit between 1 and 200")
        with transaction(self.path) as db:
            clauses = [f"{json_text(db.dialect, 'request', 'scope', key)}=:{key}" for key in scope]
            if before is not None:
                clauses.append("rowid<:before")
            if status is not None:
                clauses.append("status=:status")
            rows = db.execute(f"""SELECT rowid AS cursor,job_id,topic,status,error,draft_revision,memory_revision,
                {json_text(db.dialect, 'request', 'scope')} AS scope,
                {json_text(db.dialect, 'request', 'question')} AS question,
                {json_array_length(db.dialect, 'source_cuts')} AS source_count,publication_ref FROM dreaming_jobs WHERE """
                + " AND ".join(clauses) + " ORDER BY rowid DESC LIMIT :limit",
                {**scope, "before": before, "status": status, "limit": limit + 1}).fetchall()
        items = []
        for row in rows[:limit]:
            item = dict(row)
            item["scope"] = json.loads(item["scope"])
            item["publication_ref"] = json.loads(item["publication_ref"]) if item["publication_ref"] else None
            items.append(item)
        return {"items": items, "next_before": items[-1]["cursor"] if len(rows) > limit else None}

    def sync(self, job_id: str) -> dict:
        job = self.get(job_id)
        previous = job
        if job["run"] is None:
            return job
        if job["status"] == "cancelled":
            return job
        try:
            self.runs.refresh("dreaming:" + job_id)
        except NotReady:
            if self.recovery._control(job_id)["operation"] not in {"pause", "cancel"}:
                raise
            return self.get(job_id)
        job = self.get(job_id)
        if job["status"] in {"invalid_output", "needs_revision"}:
            if self.recovery._control(job_id)["operation"] in {"pause", "cancel"}:
                return job
            try:
                draft = self._native_draft(job)
            except ValueError:
                if job["status"] == "invalid_output":
                    return self.repair(job_id, command_id="auto-draft:" + job["run"]["run_id"] + ":" + str(job["draft_revision"]),
                                       expected_draft_revision=job["draft_revision"], author="validator")
                return job
            return self._accept_completed(job, draft)
        if job["status"] in {"published", "publishing", "conflict", "ready", "cancelled", "failed"}:
            return job
        run = job["run"]
        self.recovery.advance(job)
        if run["status"] == "completed":
            try:
                draft = self._native_draft(job)
            except (ValueError, TypeError) as exc:
                self._finish_without_publication(job_id, "invalid_output", str(exc), source=job)
            else:
                try:
                    self.set_draft(job_id, summary=draft["summary"], working_memory=draft["working_memory"],
                                   expected_revision=job["draft_revision"], author="harness:" + run["run_id"])
                except Conflict:
                    if self.get(job_id)["draft_revision"] == job["draft_revision"]:
                        raise
        elif run["status"] in {"cancelled", "failed"}:
            self._finish_without_publication(job_id, run["status"], encode(run["error"]) if run["error"] else None, source=job)
        return self._project_trace(job_id, previous=previous)

    def repair(self, job_id, *, command_id, expected_draft_revision, feedback="", author="human"):
        from .draft_continuation import repair
        repair(self, job_id, command_id=command_id, expected_draft_revision=expected_draft_revision,
               feedback=feedback, author=author)
        return self._project_trace(job_id)

    def _accept_completed(self, job, draft):
        run = job["run"]
        if run["status"] != "completed" or not run["events_complete"]:
            raise NotReady("The current candidate requires a complete native receipt")
        return self.set_draft(job["job_id"], **draft, expected_revision=job["draft_revision"], author="harness:" + run["run_id"])

    def _native_draft(self, job):
        with transaction(self.path) as db:
            row = db.execute("SELECT snapshot FROM auxiliary_runs WHERE run_id=:run",
                             {"run": job["run"]["run_id"]}).fetchone()
        snapshot = json.loads(row["snapshot"] or "{}")
        return self._parse_draft((snapshot.get("result") or {}).get("content", []))

    @classmethod
    def _parse_draft(cls, content):
        text = "\n".join(block["text"] for block in content if block.get("type") == "text").strip()
        draft = json.loads(text)
        cls._validate_draft(draft)
        return {key: draft[key] for key in ("summary", "working_memory")}

    @staticmethod
    def _validate_draft(draft: dict) -> None:
        if not isinstance(draft, dict) or not all(isinstance(draft.get(key), str) for key in ("summary", "working_memory")):
            raise ValueError("Dreaming output needs summary and working_memory strings")
        if not draft["summary"].strip() or not draft["working_memory"].strip():
            raise ValueError("summary and working_memory must not be empty")

    @staticmethod
    def _injection_limit(scope):
        return 2000 if scope.get("project_id") else 3000

    @staticmethod
    def _context_text(scope: dict, topic: str, summary: str) -> str:
        label = "Project" if scope.get("project_id") else "User"
        return f"## {label} Dreaming: {topic}\n{summary}"

    def set_draft(self, job_id: str, *, summary: str, working_memory: str,
                  expected_revision: int, author: str) -> dict:
        """Save a full candidate, including a human correction, without publishing."""
        job = self.get(job_id)
        draft = {"summary": summary, "working_memory": working_memory}
        self._validate_draft(draft)
        if not job["run"] or job["run"]["status"] != "completed":
            raise NotReady("drafts require a completed Dreaming Run")
        if not author.strip():
            raise ValueError("draft author must not be empty")
        if author.startswith("harness:") and author != "harness:" + job["run"]["run_id"]:
            raise Conflict("A newer Dreaming Run owns the candidate")
        keys = {"job_id": job_id, "scope_key": digest(job["scope"]), "topic": job["topic"]}
        with transaction(self.path, write=True, owners=_owners(keys["scope_key"], job["topic"], job_id)) as db:
            row = db.execute("SELECT * FROM dreaming_jobs WHERE job_id=:job_id", keys).fetchone()
            if row["status"] in {"published", "publishing", "no_changes", "cancelled", "failed", "conflict"}:
                raise Conflict("this job no longer accepts draft edits")
            if row["draft_revision"] != expected_revision:
                raise Conflict("draft revision changed")
            current = db.execute("SELECT run_id FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid DESC LIMIT 1",
                                 {"owner": "dreaming:" + job_id}).fetchone()
            if current["run_id"] != job["run"]["run_id"]:
                raise Conflict("A newer Dreaming Run owns the candidate")
            state = db.execute("SELECT * FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic", keys).fetchone()
            if state["memory_revision"] != row["memory_revision"] or state["active_job"] != job_id:
                raise Conflict("topic working memory changed since this job began")
            saved = db.execute("SELECT author,content FROM dreaming_drafts WHERE job_id=:job_id AND revision=:revision",
                               {**keys, "revision": expected_revision}).fetchone()
            if saved and author == "harness:" + current["run_id"] and saved["author"] == author and json.loads(saved["content"]) == draft:
                db.execute("UPDATE dreaming_jobs SET status='ready',error=NULL WHERE job_id=:job_id", keys)
            else:
                revision = expected_revision + 1
                db.execute("""INSERT INTO dreaming_drafts(job_id,revision,author,content)
                    VALUES(:job_id,:revision,:author,:content)""",
                           {**keys, "revision": revision, "author": author, "content": encode(draft)})
                db.execute("""UPDATE dreaming_topics SET memory=:memory,memory_revision=memory_revision+1
                    WHERE scope_key=:scope_key AND topic=:topic""", {**keys, "memory": working_memory})
                db.execute("""UPDATE dreaming_jobs SET draft=:draft,draft_revision=:revision,
                    memory_revision=memory_revision+1,status='ready',error=NULL WHERE job_id=:job_id""",
                           {**keys, "draft": encode(draft), "revision": revision})
        return self._project_trace(job_id)

    def _finish_without_publication(self, job_id: str, status: str, error: str | None, *, source=None) -> None:
        job = self._job(job_id)
        with transaction(self.path, write=True, owners=_owners(job["scope_key"], job["topic"], job_id)) as db:
            if source is not None:
                current = db.execute("SELECT run_id FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid DESC LIMIT 1",
                                     {"owner": "dreaming:" + job_id}).fetchone()
                live = db.execute("SELECT status,draft_revision FROM dreaming_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
                source_run_id = source["run"].get("planned_run_id", source["run"]["run_id"])
                if (current["run_id"] != source_run_id or live["status"] != source["status"]
                        or live["draft_revision"] != source["draft_revision"]):
                    return
            db.execute("UPDATE dreaming_jobs SET status=:status,error=:error WHERE job_id=:job_id",
                       {"status": status, "error": error, "job_id": job_id})
            if status != "invalid_output":
                db.execute("UPDATE dreaming_topics SET active_job=NULL WHERE active_job=:job_id", {"job_id": job_id})

    def publish(self, job_id: str) -> dict:
        job = self.get(job_id)
        if job["status"] == "published":
            projection_schema = getattr(self.file_publisher, "projection_schema", None)
            if self.file_publisher and (not job["publication_files"] or job["publication_files"].get("error")
                    or projection_schema and job["publication_files"].get("schema") != projection_schema):
                publication = json.loads(self._job(job_id)["publication_request"])
                files = self._publish_files(job, publication, job["publication_ref"])
                with transaction(self.path, write=True, owner=("dreaming-job", job_id)) as db:
                    db.execute("UPDATE dreaming_jobs SET publication_files=:files WHERE job_id=:job_id",
                               {"job_id": job_id, "files": encode(files)})
            return self._project_trace(job_id)
        if job["status"] == "ready":
            self._validate_draft(job["draft"])
        keys = {"scope_key": digest(job["scope"]), "topic": job["topic"], "job_id": job_id}
        owners = _owners(keys["scope_key"], job["topic"], job_id, automatic=bool(job["automatic"]))
        with transaction(self.path, write=True, owners=owners) as db:
            row = db.execute("SELECT * FROM dreaming_jobs WHERE job_id=:job_id", keys).fetchone()
            if row["status"] == "published":
                return self.get(job_id)
            if row["status"] not in {"ready", "publishing"}:
                raise NotReady("Dreaming has no complete candidate ready to publish")
            if row["publication_request"]:
                publication = json.loads(row["publication_request"])
            else:
                topic = db.execute("SELECT * FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic", keys).fetchone()
                if topic["memory_revision"] != row["memory_revision"]:
                    raise Conflict("working memory changed since this job began")
                draft = json.loads(row["draft"])
                base = json.loads(row["base_ref"]) if row["base_ref"] else None
                cuts = json.loads(row["source_cuts"])
                sources = json.loads(topic["covered"])
                if not job["owner_feedback"]:
                    sources.update({cut["source_id"]: cut for cut in cuts})
                lineage = list(sources.values())
                if job["owner_feedback"]:
                    lineage.extend(cut for cut in cuts if cut not in lineage)
                    lineage.append({"kind": "owner_feedback", "job_id": job_id,
                                    "scope": job["scope"], **job["owner_feedback"]})
                lineage.extend(json.loads(row["mature_refs"]))
                if base:
                    lineage.append({"kind": "prior_memory", "ref": base, "scope": job["scope"]})
                publication = {"scope": job["scope"], "kind": "memory_summary", "title": row["topic"],
                               "text": draft["summary"], "sources": lineage, "object_id": topic["object_id"],
                               "base_version": base["version_id"] if base else None,
                               "operation_id": "dreaming-publish-" + digest([job_id, row["draft_revision"], row["scope_key"]])}
                db.execute("UPDATE dreaming_jobs SET publication_request=:publication,status='publishing' WHERE job_id=:job_id",
                           {**keys, "publication": encode(publication)})
        try:
            ref = self.publisher.publish_text(**publication)
        except Conflict as exc:
            self._finish_without_publication(job_id, "conflict", str(exc))
            raise
        if ref.get("object_id") != publication["object_id"] or not ref.get("version_id"):
            raise ValueError("Universe returned an invalid publication reference")
        files = self._publish_files(job, publication, ref)
        with transaction(self.path, write=True, owners=owners) as db:
            row = db.execute("SELECT * FROM dreaming_jobs WHERE job_id=:job_id", keys).fetchone()
            if row["status"] != "published":
                topic = db.execute("SELECT * FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic", keys).fetchone()
                covered = json.loads(topic["covered"])
                if not job["owner_feedback"]:
                    covered.update({cut["source_id"]: cut for cut in json.loads(row["source_cuts"])})
                if topic["memory_revision"] != row["memory_revision"]:
                    raise Conflict("working memory changed while publishing; published object retained")
                db.execute("UPDATE dreaming_topics SET covered=:covered,active_job=NULL WHERE scope_key=:scope_key AND topic=:topic",
                           {**keys, "covered": encode(covered)})
                db.execute("UPDATE dreaming_jobs SET status='published',publication_ref=:ref,publication_files=:files,error=NULL WHERE job_id=:job_id",
                           {**keys, "ref": encode(ref), "files": encode(files) if files else None})
                automatic = json.loads(row["request"]).get("automatic")
                if automatic:
                    db.execute("""UPDATE dreaming_automatic SET source_cursor=
                        CASE WHEN source_cursor<:through THEN :through ELSE source_cursor END WHERE scope_key=:scope_key""",
                               {**keys, "through": automatic["through_source"]})
        return self._project_trace(job_id)

    def _publish_files(self, job, publication, ref):
        if self.file_publisher is None:
            return None
        from ..knowledge.client import UniverseConflict
        try:
            return self.file_publisher.publish(job, publication, ref)
        except UniverseConflict as error:
            if error.code != "file_conflict":
                raise
            # A human edit to a readable copy cannot discard the publication or
            # indefinitely prevent the mind from learning the next source cut.
            return {"error": {"code": error.code, "message": str(error)}}

    def input(self, job_id: str, message: Message, command_id: str) -> dict:
        return self._run_command(job_id, "input", message, command_id)

    def _run_command(self, job_id, operation, payload, command_id):
        self.get(job_id)
        owner = "dreaming:" + job_id
        with transaction(self.path, write=True, owner=("auxiliary-owner", owner)) as db:
            rows = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid", {"owner": owner}).fetchall()
            saved = next((row for row in rows if db.execute("SELECT 1 FROM auxiliary_commands WHERE command_id=:command",
                {"command": "aux-" + digest([owner, row["branch_id"], command_id])}).fetchone()), None)
            selected = saved if saved is not None else rows[-1]
            if saved is None and project_run(dict(selected))["status"] in {"completed", "failed", "cancelled"}:
                raise Conflict("A terminal Run cannot receive new input or tool results")
            RunBindings.enqueue(db, owner, selected["branch_id"], operation, payload, command_id)
        self.runs.flush(owner)
        return self._project_trace(job_id)

    def control(self, job_id: str, operation: str, command_id: str) -> dict:
        if operation not in {"pause", "resume", "cancel"}:
            raise ValueError("operation must be pause, resume or cancel")
        job = self.get(job_id)
        if job["status"] == "publishing":
            raise Conflict("publication is in flight; recover its receipt before changing control")
        if job["status"] in {"published", "no_changes", "conflict", "cancelled"}:
            return self._project_trace(job_id)
        self.recovery.control(job_id, operation, command_id)
        if self.recovery._control(job_id)["operation"] != operation:
            return self.get(job_id)
        job = self.get(job_id)
        if operation == "cancel" and job["run"]["status"] in {"completed", "pending"}:
            self._finish_without_publication(job_id, "cancelled", None)
            return self._project_trace(job_id)
        if operation == "resume" and job["status"] == "needs_revision":
            return self.repair(job_id, command_id="resume-draft:" + command_id,
                               expected_draft_revision=job["draft_revision"], author="control")
        self.sync(job_id)
        return self._project_trace(job_id)

    def tool_result(self, job_id: str, result: ToolResult, command_id: str) -> dict:
        return self._run_command(job_id, "tool_result", result, command_id)

    def context(self, scope: Scope, *, topic: str | None = None, exact_scope=False,
                task: str | None = None) -> list[dict]:
        from .context import context
        return context(self, scope, topic=topic, exact_scope=exact_scope, task=task)

    def memory(self, scope: Scope, topic: str) -> dict:
        with transaction(self.path) as db:
            row = db.execute("SELECT memory,memory_revision,covered FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic",
                             {"scope_key": digest(_scope(scope)), "topic": topic}).fetchone()
        if row is None:
            raise KeyError(topic)
        return {"text": row["memory"], "revision": row["memory_revision"], "covered": json.loads(row["covered"])}

    def pending_ids(self) -> list[str]:
        """Invalid candidates continue under their existing allowance and controls."""
        with transaction(self.path) as db:
            status = json_text(db.dialect, "r.control_data", "snapshot", "status")
            rows = db.execute(f"""SELECT j.job_id,j.status,r.run_id,{status} AS run_status
                FROM dreaming_jobs j LEFT JOIN auxiliary_runs r ON r.rowid=(
                    SELECT rowid FROM auxiliary_runs WHERE owner='dreaming:' || j.job_id ORDER BY rowid DESC LIMIT 1)
                WHERE j.status IN ('running','ready','publishing') OR (j.status IN ('invalid_output','needs_revision') AND COALESCE(
                    (SELECT c.operation FROM dreaming_context_controls c WHERE c.job_id=j.job_id ORDER BY c.seq DESC LIMIT 1),'')
                    NOT IN ('pause','cancel')) ORDER BY j.rowid""").fetchall()
        result = []
        for row in rows:
            if row["status"] == "needs_revision":
                if row["run_status"] != "completed":
                    continue
                try:
                    self._native_draft({"run": {"run_id": row["run_id"]}})
                except (ValueError, TypeError):
                    continue
            result.append(row["job_id"])
        return result

    def recover(self) -> list[dict]:
        return [self.publish(job_id) if self.get(job_id)["status"] == "publishing"
                else self.sync(job_id) for job_id in self.pending_ids()]
