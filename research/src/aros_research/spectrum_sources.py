"""Recorded Step/Spirit ownership and immutable incremental Spectrum sources."""
from hashlib import sha256
import json

from .core.store import encode, now
from .context.meta_trace import output_object, result_text
from .loop_compat import EVENTS
from .storage.sql import json_text
from . import trace_views


OWNER = "(step_id=:step OR (step_id IS NULL AND :step IS NULL))"


def latest(service, sid, step_id):
    return service.store.one(f"""SELECT * FROM research_step_explanation_sources
        WHERE session_id=:session AND {OWNER}
        ORDER BY source_event DESC,created_at DESC,version DESC LIMIT 1""",
        {"session": sid, "step": step_id})


def previous_texts(service, sid, step_id, *, languages=None):
    params = {"session": sid, "step": step_id}
    language_filter = ""
    if languages is not None:
        if not languages:
            return []
        params.update({f"language{index}": language for index, language in enumerate(languages)})
        language_filter = " AND j.language IN (" + ",".join(":" + key for key in params if key.startswith("language")) + ")"
    return service.store.all(f"""SELECT language,text,source_version FROM (
        SELECT j.language,j.text,j.source_version,ROW_NUMBER() OVER(PARTITION BY j.language
            ORDER BY s.source_event DESC,s.created_at DESC,j.created_at DESC,j.id DESC) AS position
        FROM research_step_explanation_jobs j JOIN research_step_explanation_sources s
            ON s.version=j.source_version WHERE j.session_id=:session
            AND {OWNER.replace('step_id', 'j.step_id')} AND j.state='available'{language_filter}) AS narratives
        WHERE position=1 ORDER BY language""",
        params)


class Ownership:
    """Resolve the same explicit lineage used by Trajectory, without timing guesses."""

    def __init__(self, service, sid):
        self.service, self.sid = service, sid
        self.runs, self.steps, self.completed = {}, {}, {}

    def complete(self, step_id):
        if step_id not in self.completed:
            after = json_text(self.service.db.dialect, "c.checkpoint", "after_step_id")
            row = self.service.store.one(f"""SELECT r.status,r.consumed,r.snapshot,c.checkpoint FROM research_runs r
                LEFT JOIN research_run_contexts c ON c.run_id=r.id
                WHERE r.session_id=:session AND r.kind='spirit'
                AND (r.step_id=:step OR {after}=:step)
                ORDER BY r.created_at DESC,r.id DESC LIMIT 1""", {"session": self.sid, "step": step_id})
            complete = bool(row and row["status"] == "completed" and row["consumed"])
            checkpoint = json.loads(row["checkpoint"] or "{}") if row else {}
            review = checkpoint.get("step_handoff") or {}
            if complete and isinstance(review, dict) and review.get("routing"):
                try:
                    response = output_object(result_text(json.loads(row["snapshot"] or "{}")))
                except ValueError:
                    complete = False
                else:
                    handoff = response.get("handoff")
                    complete = isinstance(handoff, dict) and handoff.get("state") in {"Continue", "End"}
            self.completed[step_id] = complete
        return self.completed[step_id]

    def step(self, ident):
        if ident not in self.steps:
            self.steps[ident] = self.service.store.one("""SELECT * FROM research_steps
                WHERE session_id=:session AND id=:step""", {"session": self.sid, "step": ident})
        return self.steps[ident]

    def run(self, ident):
        if ident not in self.runs:
            rows = trace_views.runs(self.service, self.sid, run_id=ident)
            self.runs[ident] = rows[0] if rows else None
        return self.runs[ident]

    def locate(self, item):
        ref = item.get("ref", {})
        if item.get("kind") == "meta_trace" and ref.get("step_id"):
            step = self.step(ref["step_id"])
            return (step["id"], step["ordinal"]) if step and step["status"] == "committed" else None
        run_id = ref.get("run_id")
        if not run_id and ref.get("kind") == "research_event":
            event = self.service.store.one("""SELECT kind,data FROM research_events
                WHERE session_id=:session AND seq=:seq""",
                {"session": self.sid, "seq": ref["event_seq"]})
            if event and EVENTS.get(event["kind"], event["kind"]) == "loop_started":
                # Resolve lineage without changing the event's saved citation.
                data = json.loads(event["data"])
                run_id = data.get("initiator_run_id")
        if not run_id and ref.get("kind") == "research_message" and ref.get("message_id"):
            message = self.service.store.one("""SELECT p.run_id,m.source_run_id FROM research_messages m
                LEFT JOIN research_replies p ON p.message_id=m.id AND p.session_id=m.session_id
                WHERE m.session_id=:session AND m.id=:message AND m.actor='human'""",
                {"session": self.sid, "message": ref["message_id"]})
            if message:
                run_id = message["run_id"] or message["source_run_id"]
        if not run_id and item.get("kind") == "loop_started":
            first = self.service.store.one("""SELECT seq FROM research_events WHERE session_id=:session
                AND kind IN ('loop_started','cycle_started') ORDER BY seq LIMIT 1""", {"session": self.sid})
            if first and ref.get("event_seq") == first["seq"]:
                purpose = json_text(self.service.db.dialect, "c.checkpoint", "purpose")
                if latest(self.service, self.sid, None) or self.service.store.one(f"""SELECT r.id
                    FROM research_runs r JOIN research_run_contexts c ON c.run_id=r.id
                    WHERE r.session_id=:session AND r.kind='spirit' AND {purpose}='initial_dialogue'
                    LIMIT 1""", {"session": self.sid}):
                    return None, 0
        if not run_id:
            return None
        visited, initial_allowed = set(), True
        while run_id and run_id not in visited:
            visited.add(run_id)
            run = self.run(run_id)
            if run is None:
                break
            step_id = run.get("step_id") or run.get("after_step_id")
            if step_id:
                step = self.step(step_id)
                return (step["id"], step["ordinal"]) if step and step["status"] == "committed" else None
            if run["kind"] == "spirit" and run["purpose"] == "dialogue":
                initial_allowed = False
            if initial_allowed and run["purpose"] == "initial_dialogue":
                return None, 0
            run_id = run.get("parent_run_id")
        return None


def targets(service, sid, fresh, config):
    if not config["enabled"]:
        return []
    ownership, grouped = Ownership(service, sid), {}
    for item in fresh:
        location = ownership.locate(item)
        if location is None:
            continue
        step_id, ordinal = location
        group = grouped.setdefault(step_id, {"source_id": item["id"], "source_ids": [],
                                            "step_id": step_id, "ordinal": ordinal})
        if item["id"] not in group["source_ids"]:
            group["source_ids"].append(item["id"])
    result = []
    by_id = {item["id"]: item for item in fresh}
    for step_id, target in grouped.items():
        source = latest(service, sid, step_id)
        selected_ids = {part["id"] for ident in target["source_ids"]
                        for part in (by_id[ident].get("parts") or [by_id[ident]])}
        payload = json.loads(source["payload"]) if source else {}
        covered = {item["id"] for item in payload.get("source_refs", [])}
        # A pre-Spectrum source already describes its immutable Core record.
        # Its pending Meta-Trace event must not duplicate the existing explanation.
        if source and "source_refs" not in payload and (payload.get("step") or {}).get("id") == step_id:
            covered.update(ident for ident in target["source_ids"] if by_id[ident]["kind"] == "meta_trace")
        same = bool(source and selected_ids <= covered)
        jobs = {row["language"]: row for row in service.store.all("""SELECT language,state,progress_job_id
            FROM research_step_explanation_jobs WHERE source_version=:source ORDER BY created_at,id""",
            {"source": source["version"]})} if same else {}
        languages = [language for language in config["languages"] if language not in jobs]
        if not languages:
            languages = [language for language in config["languages"]
                         if jobs[language]["progress_job_id"] is not None and jobs[language]["state"] == "failed"]
        if languages:
            result.append({**target, "languages": languages,
                           "previous_source_version": source["version"] if source else None,
                           "previous_texts": previous_texts(service, sid, step_id, languages=languages)})
    return result


def frozen_step(step, checkpoint):
    """Keep the requested root as well as the Host path when a workspace alias was captured."""
    saved = {key: checkpoint.get(key) for key in ("goal_revision", "initial_goal_revision",
             "goal_revision_application", "completed_run_snapshot", "workspace_snapshot", "mode", "execution_environments")}
    root = (checkpoint.get("workspace_capture") or {}).get("relative_path")
    snapshot = saved["workspace_snapshot"]
    if root and snapshot and root != snapshot.get("relative_path"):
        saved["workspace_capture"] = {"relative_path": root}
    return {**{key: step[key] for key in ("id", "loop_id", "ordinal", "role", "phase", "run_id", "committed_at")},
            "meta_trace": json.loads(step["meta_trace"]), "artifacts": json.loads(step["artifacts"]),
            "checkpoint": saved}


def freeze(service, session, target, request):
    """Only admitted evidence is frozen; never read a moving native Run tail."""
    sid, step_id = session["id"], target["step_id"]
    refs = target["evidence_refs"]
    previous_id = target.get("previous_source_version")
    previous = service.store.one("""SELECT * FROM research_step_explanation_sources
        WHERE session_id=:session AND version=:version""",
        {"session": sid, "version": previous_id}) if previous_id else None
    if previous:
        covered = {item["id"] for item in json.loads(previous["payload"]).get("source_refs", [])}
        if {item["id"] for item in refs} <= covered:
            return previous
    step = service.store.require("research_steps", step_id) if step_id else None
    if step and (step["session_id"] != sid or step["status"] != "committed"):
        raise ValueError("Spectrum source must belong to the Session's committed Step")
    checkpoint = json.loads(step["checkpoint"]) if step else {}
    goal_revision = checkpoint.get("goal_revision", request.get("goal", {}).get("revision", session["goal_revision"]))
    goal = service.store.one("SELECT * FROM research_goals WHERE session_id=:session AND revision=:revision",
                            {"session": sid, "revision": goal_revision})
    native_refs, seen = [], set()
    for ref in refs:
        run_id, revision = ref.get("run_id"), ref.get("revision")
        if not run_id or type(revision) is not int or (run_id, revision) in seen:
            continue
        seen.add((run_id, revision))
        native = {"run_id": run_id, "revision": revision}
        if ref.get("snapshot_id"):
            native["snapshot_id"] = ref["snapshot_id"]
        else:
            saved = service.store.one("""SELECT id FROM research_native_snapshots
                WHERE session_id=:session AND run_id=:run AND revision=:revision""",
                {"session": sid, "run": run_id, "revision": revision})
            if saved:
                native["snapshot_id"] = saved["id"]
        native_refs.append(native)
    payload = {"schema": "step-explanation-source.v1", "session_id": sid,
               "scope": json.loads(session["scope"]), "original_goal": session["original_goal"], "goal": goal,
               "step": frozen_step(step, checkpoint) if step else None,
               "native_refs": native_refs, "source_refs": refs,
               "previous_source_version": target.get("previous_source_version"),
               "through_event": target["through_event"]}
    text = encode(payload)
    row = {"version": sha256(text.encode()).hexdigest(), "session_id": sid, "step_id": step_id,
           "source_run_id": step["run_id"] or "" if step else "",
           "committed_at": step["committed_at"] or "" if step else "", "payload": text,
           "created_at": now(), "source_event": target["through_event"]}
    service.db.execute("""INSERT INTO research_step_explanation_sources
        (version,session_id,step_id,source_run_id,committed_at,payload,created_at,source_event)
        VALUES(:version,:session_id,:step_id,:source_run_id,:committed_at,:payload,:created_at,:source_event)
        ON CONFLICT(version) DO NOTHING""", row)
    return row
