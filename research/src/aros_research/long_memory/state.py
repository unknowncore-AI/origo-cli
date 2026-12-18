"""Saved original traces, explicit configuration and incremental admission plans."""
from __future__ import annotations

import json
from copy import deepcopy

from aros_research.database import migrate
from aros_research.storage.heads import HEADS
from aros_research.storage.sql import json_int
from aros_research.ttcs._runs import Conflict, digest, encode, transaction


def initialize(db):
    migrate(db, HEADS["long_memory"])


def interpretation_key(coverage):
    """Exact research and human inputs, independent of event-cut bookkeeping."""
    value = {**coverage, "human_inputs_sha256": coverage.get("human_inputs_sha256", digest([]))}
    value.pop("human_inputs_cut", None)
    return digest(value)


class LongMemoryState:
    def _session(self, session_id):
        with transaction(self.path) as db:
            row = db.execute("SELECT * FROM long_memory_sessions WHERE session_id=:session", {"session": session_id}).fetchone()
        if row is None:
            raise KeyError(session_id)
        return {**dict(row), "scope": json.loads(row["scope"]), "config": json.loads(row["config"])}

    def _job(self, job_id):
        with transaction(self.path) as db:
            row = db.execute("SELECT * FROM long_memory_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
        if row is None:
            raise KeyError(job_id)
        result = dict(row)
        for key in ("request", "outputs", "errors", "publication_request", "publication_ref"):
            result[key] = json.loads(row[key]) if row[key] else None
        from aros_research.loop_compat import metadata
        plan = result["request"].get("plan", {})
        if plan.get("parent"):
            plan["parent"] = metadata(plan["parent"])
        return result

    def _write_job(self, job_id):
        # Session identity is immutable. Admission, controls and coverage share
        # this short lock; unrelated Sessions never wait for this owner.
        return transaction(self.path, write=True,
                           owner=("long-memory-session", self._job(job_id)["session_id"]))

    def configure(self, session_id, *, scope, goal, model, budget_group_id, budget=None,
                  workspace_root, expected_revision=0, enabled=True, working_directory=".",
                  models=None, fallback_models=(), dense_interval=9, sparse_interval=3,
                  output_limits=None, tools=(), external_tools=(), context_policy=None,
                  memory_directory=None, source_working_directory=None, write_scope=None):
        """Use the Session's selected routes/allowance; never allocate extra tokens."""
        if not isinstance(session_id, str) or not session_id.strip() or not isinstance(goal, str):
            raise ValueError("Session identity and its goal are required")
        if (set(scope) - {"user_id", "workspace_id", "project_id"}
                or any(not isinstance(scope.get(key), str) or not scope[key]
                       for key in ("user_id", "workspace_id"))):
            raise ValueError("scope needs user_id/workspace_id and optional project_id")
        if type(enabled) is not bool or type(expected_revision) is not int or expected_revision < 0:
            raise ValueError("enabled and expected_revision are required")
        if not model.get("model") or not workspace_root or not working_directory:
            raise ValueError("Choose a model, workspace and relative working directory")
        budget = dict(budget or {})
        if (set(budget) - {"max_turns", "max_total_tokens"}
                or any(value is not None and (type(value) is not int or value <= 0) for value in budget.values())):
            raise ValueError("Run limits are positive integers or explicitly unlimited")
        if any(type(value) is not int or value <= 0 for value in (dense_interval, sparse_interval)):
            raise ValueError("Dense/Sparse intervals count positive saved-source changes")
        limits = {"dense": 32000, "sparse": 10000, "review": 10000, **(output_limits or {})}
        if set(limits) != {"dense", "sparse", "review"} or any(type(v) is not int or v <= 0 for v in limits.values()):
            raise ValueError("Output limits must be positive for dense, sparse and review")
        roles = {"dense", "sparse", "review", *(f"{layer}.{module}" for layer in ("dense", "sparse")
                                                for module in ("history", "evidence", "trajectory"))}
        if set(models or {}) - roles or any(not value.get("model") for value in (models or {}).values()):
            raise ValueError("Choose explicit models for dense/sparse modules or review")
        for route in [model, *(models or {}).values(), *fallback_models]:
            for field in ("context_window", "max_output_tokens"):
                value = route.get(field)
                if value is not None and (type(value) is not int or value <= 0):
                    raise ValueError(f"{field} must be a positive token count when known")
        config = dict(model=model, models=dict(models or {}), budget=budget, budget_group_id=budget_group_id,
                      workspace_root=workspace_root, working_directory=working_directory,
                      fallback_models=list(fallback_models), dense_interval=dense_interval,
                      sparse_interval=sparse_interval, output_limits=limits)
        names = {tool["name"] for tool in tools}
        if not set(external_tools) <= names:
            raise ValueError("Memory external tools must be present in the inherited catalog")
        config.update(tools=deepcopy(list(tools)), external_tools=list(external_tools))
        for key, value in (("context_policy", context_policy), ("memory_directory", memory_directory),
                           ("source_working_directory", source_working_directory), ("write_scope", write_scope)):
            if value is not None:
                config[key] = deepcopy(value)
        if enabled:
            self._check_allowance(scope, config, session_id)
        with transaction(self.path, write=True, owner=("long-memory-session", session_id)) as db:
            old = db.execute("SELECT scope,revision FROM long_memory_sessions WHERE session_id=:session", {"session": session_id}).fetchone()
            if (old["revision"] if old else 0) != expected_revision:
                raise Conflict("Long-memory configuration revision changed")
            if old and any(json.loads(old["scope"])[key] != scope[key] for key in ("user_id", "workspace_id")):
                raise Conflict("A Session's saved research cannot move to another owner/workspace")
            db.execute("""INSERT INTO long_memory_sessions(session_id,scope,goal,config,revision,enabled)
                VALUES(:session,:scope,:goal,:config,:revision,:enabled) ON CONFLICT(session_id) DO UPDATE SET
                scope=excluded.scope,goal=excluded.goal,config=excluded.config,revision=excluded.revision,enabled=excluded.enabled""",
                {"session": session_id, "scope": encode(scope), "goal": goal, "config": encode(config),
                 "revision": expected_revision + 1, "enabled": int(enabled)})
        return self.configuration(session_id)

    def configuration(self, session_id):
        state = self._session(session_id)
        return {key: state[key] for key in ("session_id", "scope", "goal", "config", "revision", "enabled",
                                          "source_revision", "active_job", "dense_job", "sparse_job")}

    def _check_allowance(self, scope, config, session_id):
        group = self.runs.gateway.budget_group(config["budget_group_id"])
        bound = group.get("session_id")
        if (bound is not None and (bound != session_id or any(
                group["scope"].get(key) != scope.get(key) for key in ("user_id", "workspace_id")))
                or bound is None and group["scope"] != scope):
            raise ValueError("Select the existing budget group for this Session's scope")

    def record_steps(self, session_id, steps):
        """Retain original authored records and immutable versions, not summaries.

        The authoritative projection/hash is B4's history_selection contract.
        A corrected source creates a new version; earlier bytes remain readable.
        Inherited records must include their actual source/snapshot identity.
        """
        from aros_research.context.history_selection import history_step_record, history_step_digest, history_step_is_complete

        records = []
        for step in steps:
            if not history_step_is_complete(step):
                raise ValueError("Only saved complete Meta-Trace records can enter long memory")
            record = history_step_record(step)
            if not isinstance(record["meta_trace"], dict) or not record["meta_trace"]:
                raise ValueError("Incomplete imported history cannot attest complete Meta-Trace coverage")
            source = step.get("source") or {"session_id": session_id, "step_id": record["id"]}
            if not source.get("session_id") or source.get("step_id") != record["id"]:
                raise ValueError("Source identity must name the actual Session and Step")
            if step.get("session_id", session_id) != session_id and not step.get("source"):
                raise ValueError("Inherited Steps require their original source identity")
            coverage = {"step_id": record["id"], "ordinal": record["ordinal"],
                        "sha256": history_step_digest(record), "source": source}
            inputs = step.get("human_inputs")
            if inputs is not None:
                if not isinstance(inputs, list) or any(
                    not isinstance(item, dict) or item.get("actor") != "human" or item.get("recipient") is not None
                    or item.get("session_id") != source["session_id"] or not item.get("id")
                    for item in inputs
                ):
                    raise ValueError("Shared history inputs require original broadcast human message identities")
                record["human_inputs"] = deepcopy(inputs)
                coverage["human_inputs_sha256"] = digest(inputs)
                if step.get("human_inputs_cut"):
                    cut = step["human_inputs_cut"]
                    if (cut.get("session_id") != source["session_id"]
                            or any(type(cut.get(key)) is not int for key in ("after_event", "through_event"))
                            or not 0 <= cut["after_event"] < cut["through_event"]):
                        raise ValueError("Human input source cut must identify its recorded Session event interval")
                    record["human_inputs_cut"] = deepcopy(cut)
                    coverage["human_inputs_cut"] = deepcopy(cut)
            key = digest(source)
            version = "raw-" + digest([session_id, coverage])
            ref = {"kind": "long_memory_raw", "session_id": session_id, "version_id": version,
                   "source": source, "sha256": digest(record)}
            records.append((key, version, record, coverage, ref))
        added, changed, refs = 0, 0, []
        with transaction(self.path, write=True, owner=("long-memory-session", session_id)) as db:
            state = db.execute("SELECT source_revision FROM long_memory_sessions WHERE session_id=:session", {"session": session_id}).fetchone()
            if state is None:
                raise KeyError(session_id)
            position = db.execute("SELECT COALESCE(MAX(position),0) FROM long_memory_sources WHERE session_id=:session", {"session": session_id}).fetchone()[0]
            for key, version, record, coverage, ref in records:
                params = {"session": session_id, "key": key, "version": version}
                old = db.execute("SELECT version_id FROM long_memory_sources WHERE session_id=:session AND source_key=:key", params).fetchone()
                refs.append(ref)
                if old and old["version_id"] == version:
                    saved = db.execute("SELECT ref FROM long_memory_raw WHERE version_id=:version", params).fetchone()
                    refs[-1] = json.loads(saved["ref"])
                    continue
                raw = encode(record)
                fresh = db.execute("""INSERT INTO long_memory_raw(version_id,session_id,source_key,record,coverage,ref)
                    VALUES(:version,:session,:key,:record,:coverage,:ref) ON CONFLICT(version_id) DO NOTHING""",
                    {**params, "record": raw, "coverage": encode(coverage), "ref": encode(ref)}).rowcount
                if old and not fresh:
                    saved = db.execute("SELECT ref FROM long_memory_raw WHERE version_id=:version", params).fetchone()
                    refs[-1] = json.loads(saved["ref"])
                    continue  # Replaying an older saved version cannot rewind its current source.
                content_changed = True
                if old:
                    prior = db.execute("SELECT coverage FROM long_memory_raw WHERE version_id=:version",
                                       {"version": old["version_id"]}).fetchone()
                    content_changed = interpretation_key(json.loads(prior["coverage"])) != interpretation_key(coverage)
                if fresh:
                    if db.dialect == "postgresql":
                        from .postgres import index_source
                        index_source(db, version, raw)
                    else:
                        db.execute("""INSERT INTO long_memory_search(rowid,version_id,text)
                            SELECT rowid,version_id,record FROM long_memory_raw WHERE version_id=:version""", {"version": version})
                if old:
                    db.execute("UPDATE long_memory_sources SET version_id=:version WHERE session_id=:session AND source_key=:key", params)
                    if content_changed:
                        db.execute("UPDATE long_memory_sessions SET dense_invalid=1 WHERE session_id=:session", {"session": session_id})
                else:
                    position += 1
                    db.execute("""INSERT INTO long_memory_sources(session_id,source_key,position,version_id)
                        VALUES(:session,:key,:position,:version)""", {**params, "position": position})
                added += 1
                changed += int(content_changed)
            db.execute("UPDATE long_memory_sessions SET source_revision=source_revision+:changed WHERE session_id=:session",
                       {"changed": changed, "session": session_id})
        return {"added": added, "source_revision": state["source_revision"] + changed, "sources": refs}

    def read_source(self, session_id, ref):
        from .model_view import reference, source_identity

        with transaction(self.path) as db:
            row = db.execute("SELECT * FROM long_memory_raw WHERE session_id=:session AND version_id=:version",
                             {"session": session_id, "version": ref["version_id"]}).fetchone()
        if row is None:
            raise KeyError(ref["version_id"])
        saved_ref = json.loads(row["ref"])
        identity = source_identity(ref)
        if identity != saved_ref and identity != reference(saved_ref):
            raise Conflict("The requested original source identity/version changed")
        return {"ref": saved_ref, "record": json.loads(row["record"]), "coverage": json.loads(row["coverage"])}

    def prospect(self, session_id, query, *, limit=20):
        """Indexed original-trace retrieval; this never calls a model."""
        self._session(session_id)
        if not query.strip() or type(limit) is not int or not 1 <= limit <= 100:
            raise ValueError("Use an FTS query and a limit between 1 and 100")
        with transaction(self.path) as db:
            if db.dialect == "postgresql":
                from .postgres import word_hits
                rows = word_hits(db, session_id, query, limit, encode([]))
            else:
                rows = db.execute("""SELECT r.ref,r.coverage,snippet(long_memory_search,1,'[',']','...',32) AS excerpt
                    FROM long_memory_search JOIN long_memory_raw r USING(version_id)
                    JOIN long_memory_sources s ON s.version_id=r.version_id AND s.session_id=r.session_id
                    WHERE long_memory_search MATCH :query AND r.session_id=:session ORDER BY rank LIMIT :limit""",
                    {"query": query, "session": session_id, "limit": limit}).fetchall()
        return [{"ref": json.loads(row["ref"]), "coverage": json.loads(row["coverage"]), "excerpt": row["excerpt"]} for row in rows]

    def plan(self, session_id, *, force=False):
        """Read source receipts and module pointers; no provider or source-body I/O."""
        state = self._session(session_id)
        from .revisions import latest
        authored = latest(self, session_id)
        base = {"session_id": session_id, "source_revision": state["source_revision"], "revision": state["revision"],
                "status": "disabled", "kind": None, "job_id": None}
        if not state["enabled"]:
            return base
        if authored and authored["status"] != "published":
            return {**base, "status": "blocked", "revision_pending": authored["revision"]}
        if state["active_job"]:
            with transaction(self.path) as db:
                row = db.execute("SELECT status FROM long_memory_jobs WHERE job_id=:job", {"job": state["active_job"]}).fetchone()
            return {**base, "status": "active" if row["status"] in {"running", "ready", "publishing"} else "blocked",
                    "job_id": state["active_job"]}
        with transaction(self.path) as db:
            positions = {row["kind"]: row["source_revision"] for row in db.execute(
                "SELECT kind,source_revision FROM long_memory_jobs WHERE job_id IN (:dense,:sparse)",
                {"dense": state["dense_job"], "sparse": state["sparse_job"]})}
        if not state["source_revision"]:
            return {**base, "status": "up_to_date"}
        dense_due = state["dense_invalid"] or state["source_revision"] - positions.get("dense", 0) >= state["config"]["dense_interval"]
        sparse_due = (state["source_revision"] - positions.get("sparse", 0) >= state["config"]["sparse_interval"]
                      or (force and state["source_revision"] > positions.get("sparse", 0))
                      or positions.get("dense", 0) > positions.get("sparse", 0))
        kind = "dense" if dense_due else "sparse" if sparse_due else None
        if kind is None:
            return {**base, "status": "up_to_date" if state["source_revision"] == positions.get("sparse", 0) else "not_due"}
        with transaction(self.path) as db:
            rows = db.execute("""SELECT r.ref,r.coverage FROM long_memory_sources s
                JOIN long_memory_raw r USING(version_id) WHERE s.session_id=:session ORDER BY s.position""", {"session": session_id}).fetchall()
        refs = [json.loads(row["ref"]) for row in rows]
        coverage = [json.loads(row["coverage"]) for row in rows]
        anchor = self._job(state["dense_job"]) if kind == "sparse" and state["dense_job"] else None
        anchored = {interpretation_key(item) for item in anchor["request"]["plan"]["coverage"]} if anchor else set()
        plan = {**base, "status": "ready", "kind": kind, "coverage": coverage, "coverage_sha256": digest(coverage),
                "source_refs": refs, "raw_refs": [ref for ref, claim in zip(refs, coverage) if interpretation_key(claim) not in anchored],
                "anchor_job": state["dense_job"] if anchor else None}
        if authored:
            plan["authored_revision"] = authored["revision"]
        plan["job_id"] = "long-memory-" + digest(plan)
        return plan

    def due_sessions(self):
        """Indexed metadata polling; full manifests are built only for due work."""
        with transaction(self.path) as db:
            dense = json_int(db.dialect, "s.config", "dense_interval")
            sparse = json_int(db.dialect, "s.config", "sparse_interval")
            return [row[0] for row in db.execute(f"""SELECT s.session_id FROM long_memory_sessions s
                LEFT JOIN long_memory_jobs d ON d.job_id=s.dense_job
                LEFT JOIN long_memory_jobs p ON p.job_id=s.sparse_job
                WHERE s.enabled=1 AND s.active_job IS NULL AND s.source_revision>0 AND
                (s.dense_invalid=1 OR s.source_revision-COALESCE(d.source_revision,0)>={dense}
                OR s.source_revision-COALESCE(p.source_revision,0)>={sparse}
                OR COALESCE(d.source_revision,0)>COALESCE(p.source_revision,0)) ORDER BY s.rowid""")]
