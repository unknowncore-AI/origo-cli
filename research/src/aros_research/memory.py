"""Committed research capture and published memory, without an execution loop."""
from __future__ import annotations

from hashlib import sha256
import json
from typing import Any, Mapping, Sequence, TYPE_CHECKING

from .dreaming import DreamingService, SourceCut
from .knowledge import UniverseClient, UniverseConflict, UniverseNotFound
from .capture_format import SCHEMA, pack, restore

if TYPE_CHECKING:
    from aros_protocol import ModelConfig, RunBudget, ToolSpec


def _json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


def _scope(value: Mapping[str, str]) -> dict[str, str]:
    scope = dict(value)
    if set(scope) - {"user_id", "workspace_id", "project_id"}:
        raise ValueError("unexpected research scope field")
    if any(not isinstance(scope.get(key), str) or not scope[key] for key in ("user_id", "workspace_id")):
        raise ValueError("research scope needs user_id and workspace_id")
    if "project_id" in scope and (not isinstance(scope["project_id"], str) or not scope["project_id"]):
        raise ValueError("project_id must be a nonempty string when present")
    return scope


def _references(value: Any) -> list[dict[str, Any]]:
    """Preserve explicit versioned references; a workspace path is not a version."""
    found: dict[str, dict[str, Any]] = {}

    def walk(node: Any) -> None:
        if isinstance(node, dict):
            if all(isinstance(node.get(key), str) and node[key] for key in ("origin", "object_id", "version_id")):
                found.setdefault(_json(node), node)
            else:
                for child in node.values():
                    walk(child)
        elif isinstance(node, list):
            for child in node:
                walk(child)

    walk(value)
    return list(found.values())


def _step_context(session: Mapping[str, Any], step: dict, scope: dict) -> dict:
    """Select related records before serializing; never copy the Session history."""
    runs = [run for run in session.get("runs", [])
            if run.get("id") == step.get("run_id") or run.get("step_id") == step["id"]]
    run_ids = {run["id"] for run in runs}
    if step.get("run_id"):
        run_ids.add(step["run_id"])
    decisions = [row for row in session.get("decisions", [])
                 if row.get("step_id") == step["id"] or row.get("run_id") in run_ids]
    goal_revision = step["checkpoint"].get("goal_revision", step.get("goal_revision"))
    revisions = {revision for revision in (goal_revision, *(row.get("goal_revision") for row in decisions))
                 if revision is not None}
    goals = [row for row in session.get("goal_versions", []) if row.get("revision") in revisions]
    if (session.get("goal_revision") in revisions and "goal" in session
            and not any(row.get("revision") == session["goal_revision"] for row in goals)):
        goals.append({"revision": session["goal_revision"], "goal": session["goal"]})

    message_ids = {row["source_message_id"] for row in goals if row.get("source_message_id")}
    contexts = [step["checkpoint"]]
    for run in runs:
        contexts.extend([run.get("snapshot") or {}, run.get("spec") or {}])
    for context in contexts:
        # Accept the native RunSpec and the earlier create-command envelope.
        for candidate in (context, context.get("spec") or {}):
            for message in candidate.get("messages", []):
                identifier = message.get("message_id", message.get("id"))
                if identifier:
                    message_ids.add(identifier)
    conversation = [row for row in session.get("conversation", [])
                    if row.get("step_id") == step["id"] or row.get("run_id") in run_ids
                    or row.get("id") in message_ids]
    projected = {key: session[key] for key in ("id", "original_goal", "workspace_root", "created_at", "last_event_seq")
                 if key in session}
    projected.update(scope=scope, runs=runs, goal_versions=goals, conversation=conversation, decisions=decisions)
    if goal_revision is not None:
        projected["goal_revision"] = goal_revision
        goal = next((row for row in goals if row.get("revision") == goal_revision), None)
        if goal is not None and "goal" in goal:
            projected["goal"] = goal["goal"]
    return json.loads(_json(projected))


class ResearchMemory:
    """Use the existing Universe owner and configured Dreaming service.

    Pass SupportAPI.dreaming(scope) as `dreaming` to reuse its summary_counter
    and canonical Dreaming state. This adapter creates neither a counter nor
    an object store. Capturing completed work never creates a Harness Run.
    """

    def __init__(self, universe: UniverseClient, dreaming: DreamingService):
        self.universe = universe
        self.dreaming = dreaming

    def _remember_cut(self, scope: dict, cut: SourceCut) -> SourceCut:
        self.dreaming.record_sources(scope, [cut])
        return cut

    def _first_capture(self, object_id: str, scope: dict[str, str]) -> tuple[dict, dict] | None:
        # History cursors freeze their version range. Later annotations to the
        # object cannot replace the first capture or move its source watermark.
        cursor = None
        first = None
        try:
            while True:
                page = self.universe.history(object_id, scope=scope, cursor=cursor, limit=100)
                if page["items"]:
                    first = page["items"][-1]["ref"]
                cursor = page.get("next_cursor")
                if cursor is None:
                    break
        except UniverseNotFound:
            return None
        if first is None:
            return None
        record = json.loads(self.universe.read_bytes(first, scope=scope))
        return first, record

    @staticmethod
    def _cut(ref: dict, record: dict, *, identity: dict, step: dict) -> SourceCut:
        if (record.get("schema") not in {"research-step-capture.v1", "research-step-capture.v2", SCHEMA}
                or record.get("identity") != identity or restore(record).get("step") != step):
            raise UniverseConflict("conflict", "the committed Step identity already has different captured content")
        return SourceCut(
            source_id=f"{ref['origin']}:{ref['object_id']}",
            session_id=identity["session_id"],
            through_step=record["step"]["ordinal"],
            through_event=record["capture"]["session_event_seq"],
            refs=[{**ref, "scope": record["identity"]["scope"]}],
        )

    def capture_step(
        self, session_snapshot: Mapping[str, Any], step: Mapping[str, Any],
    ) -> SourceCut:
        """Publish exact Step-local research evidence, without an LLM.

        v3 stores the complete `step`, including MetaTrace, checkpoint and any
        trace fields. Identical native-context text is stored once with checked
        record-local pointers; restore() reconstructs every original field.
        Existing v1/v2 publications retain their exact identity and bytes.
        `session_snapshot` is
        a projection: identity/scope, original goal, workspace, creation time,
        observation watermark, and full records of Runs owned by this Step
        (including retries), applicable goal versions, related messages and
        decisions. Messages qualify by Step/Run association or by IDs in the
        checkpoint, Run messages or goal provenance. Goal text is selected by
        checkpoint revision, never replaced by a later current goal.

        Other Steps, unrelated Runs/conversations, global Spirit memory and
        aggregate Session state are not copied. Already embedded history in
        this Step's real checkpoint/Run context is preserved, not expanded into
        older snapshots. The caller may supply only these projected fields and
        omit `steps`; if supplied, that list must contain the matching Step.
        The minimum Session projection is id, scope and last_event_seq. Include
        original_goal and available related records to retain their evidence.
        When a goal-version row is unavailable, current goal text is used only
        for an exactly matching revision, without inventing provenance fields.
        Other unavailable records stay absent rather than being reconstructed.

        `through_step` is the real Step ordinal. `through_event` is the supplied
        Session snapshot's watermark, not a fabricated Step-commit event. Each
        Step has its own source identity, so capturing an old Step at a newer
        watermark cannot mark another Step covered. The checkpoint is retained
        exactly; no live files are read or represented as a filesystem snapshot.
        """
        session = session_snapshot
        committed = json.loads(_json(dict(step)))
        scope = _scope(session["scope"])
        session_id = session["id"]
        if not isinstance(session_id, str) or not session_id:
            raise ValueError("Session identity is required")
        if committed.get("status") != "committed" or committed.get("session_id") != session_id:
            raise ValueError("capture requires a committed Step from this Session")
        if not isinstance(committed.get("id"), str) or not committed["id"]:
            raise ValueError("Step identity is required")
        ordinal, event_seq = committed.get("ordinal"), session.get("last_event_seq")
        if type(ordinal) is not int or ordinal <= 0 or type(event_seq) is not int or event_seq < 0:
            raise ValueError("capture requires the actual Step ordinal and Session event cursor")
        if not isinstance(committed.get("meta_trace"), dict) or not isinstance(committed.get("checkpoint"), dict):
            raise ValueError("committed MetaTrace and checkpoint must be present")
        if committed["checkpoint"].get("session_id", session_id) != session_id:
            raise ValueError("checkpoint belongs to a different Session")
        if "steps" in session and not any(item == committed for item in session["steps"]):
            raise ValueError("Step is not present in the supplied Session snapshot")
        identity = {"scope": scope, "session_id": session_id, "step_id": committed["id"]}
        key = sha256(_json(identity).encode("utf-8")).hexdigest()
        object_id, command_id = "research-step-" + key, "capture-step-" + key
        existing = self._first_capture(object_id, scope)
        if existing is not None:
            return self._remember_cut(scope, self._cut(*existing, identity=identity, step=committed))

        projected = _step_context(session, committed, scope)
        sources = _references({"step": committed, "context": projected})
        record = {
            "schema": SCHEMA, "identity": identity, "step": committed,
            "capture": {"session_event_seq": event_seq, "event_cursor_kind": "session_snapshot_watermark",
                        "filesystem_snapshot": False, "command_id": command_id},
            "session_snapshot": projected, "sources": sources,
        }
        record = pack(record)
        try:
            published = self.universe.publish(
                command_id=command_id, scope=scope, kind="research_step",
                title=f"Session {session_id}, Step {ordinal}", text=_json(record), object_id=object_id,
                media_type="application/json", sources=sources,
                metadata={"schema": SCHEMA, "session_id": session_id, "step_id": committed["id"],
                          "step_ordinal": ordinal, "captured_event_seq": event_seq},
            )
        except UniverseConflict:
            # Two notifications can observe different later Session states. The
            # first durable capture wins only if the committed Step is identical.
            existing = self._first_capture(object_id, scope)
            if existing is None:
                raise
            return self._remember_cut(scope, self._cut(*existing, identity=identity, step=committed))
        return self._remember_cut(scope, self._cut(published["ref"], record, identity=identity, step=committed))

    def shared_context(self, scope: Mapping[str, str], *, task: str | None = None) -> list[dict[str, Any]]:
        """Read published user/current-project summaries at the next call boundary."""
        return self.dreaming.context(_scope(scope), task=task)

    def capture_dialogue(self, record: Mapping[str, Any]) -> SourceCut:
        """Publish an already frozen dialogue/Mind batch without inventing a Step.

        The caller owns its immutable record and message/Mind cursors. Universe
        owns command replay; Dreaming owns admission and learning coverage.
        """
        from .dialogue_capture import SCHEMA as DIALOGUE_SCHEMA
        if record.get("schema") != DIALOGUE_SCHEMA or not (record.get("messages") or record.get("minds")):
            raise ValueError("Capture requires a frozen dialogue or Mind source batch")
        identity = record["identity"]
        scope = _scope(identity["scope"])
        event = record["capture"]["session_event_seq"]
        if (not identity.get("session_id") or not identity.get("capture_id")
                or type(event) is not int or event <= 0):
            raise ValueError("Capture requires its actual Session and frozen event identity")
        key = sha256(_json(identity).encode("utf-8")).hexdigest()
        published = self.universe.publish(
            command_id="capture-dialogue-" + key, scope=scope, kind="research_dialogue",
            title=f"Session {identity['session_id']}, dialogue/Mind source at event {event}",
            object_id="research-dialogue-" + key, text=_json(record), media_type="application/json",
            sources=_references(record), metadata={"schema": DIALOGUE_SCHEMA, "session_id": identity["session_id"],
                "capture_id": identity["capture_id"], "captured_event_seq": event, "ranges": record["ranges"]})
        ref = published["ref"]
        cut = SourceCut(source_id=f"{ref['origin']}:{ref['object_id']}", session_id=identity["session_id"],
                        through_step=0, through_event=event, refs=[{**ref, "scope": scope}])
        return self._remember_cut(scope, cut)

    def learn(
        self, job_id: str, *, scope: Mapping[str, str], source_cuts: Sequence[SourceCut],
        topic: str, question: str, model: ModelConfig, tools: Sequence[ToolSpec],
        budget: RunBudget, workspace_root: str, external_tools: Sequence[str] = (),
        working_directory: str | None = None,
    ) -> dict[str, Any]:
        """Start explicitly requested scoped Dreaming, never a research Session."""
        if not budget:
            raise ValueError("an explicit Dreaming budget is required")
        return self.dreaming.submit(
            job_id, topic=topic, scope=_scope(scope), source_cuts=source_cuts, question=question,
            model=model, tools=tools, budget=budget, workspace_root=workspace_root,
            external_tools=external_tools,
            working_directory=working_directory,
        )
