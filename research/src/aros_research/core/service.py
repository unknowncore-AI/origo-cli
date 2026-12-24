"""Session/Loop/Step authority using the shared Rust Run gateway."""
from __future__ import annotations

from copy import deepcopy
from contextlib import nullcontext
from functools import cached_property
import base64
import json
from pathlib import PurePosixPath
from typing import TYPE_CHECKING

from aros_research.context import ContextCompiler, MODES, ROLES
from aros_research.context.compiler import text_message
from aros_research.database import Connection
from aros_research.storage.sql import json_text
from aros_research.spirit.communication import validate_actor, tool_result
from aros_research.workspace_layout import session_directory as standard_session_directory
from aros_research.workspace_layout import initial_directories
from .session_ids import allocate_session_id
from .context_policy import UNSET
from .store import ResearchStore, encode, identity, now, validate_session_id

if TYPE_CHECKING:
    from aros_research.harness import RunGateway

TERMINAL = {"completed", "failed", "cancelled"}


def decoded(row, *fields):
    if row is None:
        return None
    result = dict(row)
    for key in ("trace_spec", "trace_snapshot", "trace_checkpoint", "trace_record", "control_data"):
        result.pop(key, None)
    for key in fields:
        if result.get(key) is not None:
            result[key] = json.loads(result[key])
    if "content" in fields:
        for key in ("sources", "conversation_anchor"):
            if isinstance(result.get(key), str):
                result[key] = json.loads(result[key])
    return result


def nonempty(value, label):
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{label} must be nonempty text")
    return value


class ResearchService:
    """One connection per worker. Reads never dispatch research or model work."""

    def __init__(self, database: Connection, gateway: RunGateway, *, shared_context=None, history_context=None,
                 knowledge_context=None, tool_catalog=None, support_work=None, support_control=None,
                 bind_deferred_models=None):
        self.store = ResearchStore(database)
        self.db = database
        self.gateway = gateway
        self.shared_context = shared_context or (lambda scope, *, task=None: [])
        self.history_context = history_context
        self.knowledge_context = knowledge_context or (lambda scope, session_id, **kwargs: None)
        self.tool_catalog = tool_catalog
        self.support_work = support_work
        self.support_control = support_control
        self.bind_deferred_models = bind_deferred_models
        from aros_research.lifecycle import ResearchLifecycle
        self.lifecycle = ResearchLifecycle(self)
        from aros_research.organization import ResearchOrganization
        self.organization = ResearchOrganization(self)
        from aros_research.session_metadata import SessionMetadata
        self.metadata = SessionMetadata(self)

    @cached_property
    def compiler(self):
        return ContextCompiler()

    def read_shared_context(self, session_id, *, task=None, for_admission=False, run_id=None):
        if self.db.in_transaction:
            raise RuntimeError("Shared context I/O must run outside the domain transaction")
        from .tool_catalog import refresh
        refresh(self, session_id)
        from aros_research.instruction_files import refresh as refresh_instructions
        instruction_files = refresh_instructions(self, session_id)
        with self.db.transaction():
            source_cursor = self.store.event_cursor(session_id)
            session = decoded(self.store.require("research_sessions", session_id), "scope", "tools")
            state = self.context_state(session_id) if not task or self.history_context or for_admission else None
            admission_source = self.admission_context_source(state) if for_admission else None
            review = None
            if not task:
                from aros_research.context.meta_trace import research_relay
                from aros_research.spirit.boundary import continuation
                review = continuation(self, session_id)
                previous = next((step for step in reversed(state["steps"])
                    if step["loop_id"] == state["current_loop"] and step["status"] == "committed"), None)
                relay = research_relay(previous["meta_trace"]).get("rx_task", "") if previous else ""
                human = next((row for row in reversed(state["conversation"]) if row["actor"] == "human"
                              and row["kind"] not in ("mode_revision", "goal_revision")), None)
                text = "\n".join(block.get("text", "") for block in human["content"]) if human else ""
                task = "\n".join(dict.fromkeys(item for item in (state["goal"], relay, text) if item))
        entries = deepcopy(self.shared_context(session["scope"], task=task))
        history = {}
        if self.history_context:
            history = self.history_context(session_id, task=task, history_state=state) or {}
        knowledge = self.knowledge_context(session["scope"], session_id, workspace_root=session["workspace_root"])
        guidance = None
        if for_admission and run_id is not None:
            from aros_research.context.skills import writing_guidance
            guidance = writing_guidance(session, run_id)
        return {"entries": entries, "history_memory": history.get("published_memory"),
                "retrieved_history": history.get("retrieved_history"), "knowledge_map": knowledge,
                "writing_guidance": guidance,
                "instruction_files": instruction_files, "read_at": now(),
                "source_cursor": source_cursor, "completion_review": review,
                "admission_source": admission_source}

    def admission_context_source(self, session):
        from .models import resolve
        from aros_research.spirit.boundary import continuation

        parameters = {"session": session["id"]}
        loop = next((row for row in session["loops"] if row["status"] == "active"), None)
        return {
            "session": {key: value for key, value in session.items()
                        if key not in {"steps", "conversation", "spirit_memory", "usage", "budget", "pending_human_message_ids"}},
            "pending_human_message_ids": sorted(session["pending_human_message_ids"]),
            "steps": [(step["id"], step["run_id"], step["status"]) for step in session["steps"]],
            "conversation_seq": session["conversation"][-1]["seq"] if session["conversation"] else 0,
            "authored_memory_revision": self.store.one("""SELECT MAX(revision) AS revision
                FROM research_spirit_memory WHERE session_id=:session AND run_id IS NULL""", parameters)["revision"] or 0,
            "instructions": self.store.all("""SELECT target,MAX(revision) AS revision
                FROM research_instruction_versions WHERE session_id=:session GROUP BY target ORDER BY target""", parameters),
            "model": resolve(self, session["id"], loop["next_role"], mode=session["mode"]) if loop else None,
            "completion_review": continuation(self, session["id"]),
            "groups": self.store.all("""SELECT g.id,g.revision FROM research_groups g
                JOIN research_group_members m ON m.group_id=g.id WHERE m.session_id=:session ORDER BY g.id""", parameters),
        }

    def compile_context(self, session, *, shared_snapshot=None, step_event_excluded_runs=(), **kwargs):
        from .models import resolve
        from .instructions import read
        from aros_research.instruction_access import main_tools
        model_mode = None if kwargs.get("kind") == "dialogue" else session["mode"]
        model, _ = resolve(self, session["id"], kwargs["actor"], mode=model_mode)
        from .context_policy import configuration
        session = {**session, "model": model, "groups": self.organization.for_session(session["id"]),
                   "context_policy": configuration(self, session["id"], model=model)["context_policy"]}
        shared = shared_snapshot if shared_snapshot is not None else self.read_shared_context(session["id"])
        session["instruction_record"] = read(self, session["id"],
            target="spirit" if kwargs["actor"] == "SessionSpirit" else "core")
        session["tools"] = main_tools(session["tools"], kwargs["actor"], kind=kwargs.pop("kind", None))
        from .loops import context as loop_context
        session["loop_context"] = loop_context(self, session)
        session["published_memory"] = shared.get("history_memory")
        session["retrieved_history"] = shared.get("retrieved_history")
        session["knowledge_map"] = shared.get("knowledge_map")
        session["instruction_files"] = shared.get("instruction_files", [])
        if session["mode"] == "writing" and kwargs["actor"] in ROLES:
            session["writing_guidance"] = shared.get("writing_guidance")
        from aros_research.context.step_events import dialogue_runs, read_steps
        session["context_dialogues"] = dialogue_runs(self, session["id"], step_event_excluded_runs)
        messages, checkpoint = self.compiler.compile(session, shared_context=shared["entries"],
            step_event_source=lambda **selection: read_steps(self, session,
                excluded_run_ids=step_event_excluded_runs, **selection), **kwargs)
        checkpoint["session_instructions"] = {target: read(self, session["id"], target=target)
                                               for target in ("core", "spirit")}
        checkpoint["shared_context_read_at"] = shared["read_at"]
        from .modes import read as read_mode
        checkpoint["mode_selection"] = read_mode(self, session["id"])
        return messages, checkpoint

    def create_session(self, goal, *, scope, workspace_root, model=None, models=None, mode="discovery",
                       max_steps=UNSET, max_total_tokens=None, instructions="", tools=None,
                       session_id=None, command_id=None, working_directory=None, tool_policy="fixed",
                       session_directory=None, sync_instruction_files=True, include_snapshot=True,
                       context_policy=UNSET, sources=None, source_validator=None, briefing_files=None,
                       briefing_sha256=None, briefing_references=None, draft=False, execution_target=UNSET):
        from .briefing import initial_goal, initial_message, normalize_files, normalize_references, normalize_sha256, reference_text
        from aros_research.knowledge.human_sources import normalize
        from aros_research.human_identity import current_user_id
        default_steps = max_steps is UNSET
        if default_steps:
            max_steps = None
        briefing_files = normalize_files(briefing_files)
        references = normalize_references(briefing_references)
        sources = normalize(sources)
        if type(draft) is not bool:
            raise ValueError("draft must be a boolean")
        if not isinstance(goal, str) or not (briefing_files or (draft and not references)):
            nonempty(goal, "goal")
        nonempty(workspace_root, "workspace_root")
        if working_directory is not None:
            directory = PurePosixPath(nonempty(working_directory, "working_directory"))
            if directory.is_absolute() or ".." in directory.parts or "\\" in working_directory:
                raise ValueError("working_directory must be relative to the user workspace")
        declared_root = None
        if session_directory is not None:
            parent = PurePosixPath(nonempty(session_directory, "session_directory"))
            if parent.is_absolute() or not parent.parts or ".." in parent.parts or "\\" in session_directory:
                raise ValueError("session_directory must be a non-root directory relative to the user workspace")
            declared_root = parent.as_posix()
            if working_directory is not None and not PurePosixPath(working_directory).is_relative_to(parent):
                raise ValueError("working_directory must be inside session_directory")
        if mode not in MODES or (max_steps is not None and (type(max_steps) is not int or max_steps < 1)):
            raise ValueError("Select a supported research mode and a positive or unspecified Step budget")
        if max_total_tokens is not None and (type(max_total_tokens) is not int or max_total_tokens < 1):
            raise ValueError("Token budget must be positive or unspecified")
        if not scope.get("user_id") or not scope.get("workspace_id"):
            raise ValueError("A user/workspace scope and model configuration are required")
        if model is not None and (not isinstance(model, dict) or not model.get("model")):
            raise ValueError("A model configuration is required")
        if model is None and models is not None:
            raise ValueError("Explicit role choices require an explicit default model")
        if tool_policy not in {"fixed", "host"}:
            raise ValueError("Choose fixed tools or the current Host catalog")
        from .tool_catalog import main_tools
        catalog = main_tools(tools or [])
        request = dict(goal=goal, scope=scope, workspace_root=workspace_root, model=model,
                       mode=mode, max_steps=max_steps, max_total_tokens=max_total_tokens,
                       instructions=instructions, tools=catalog, session_id=session_id)
        if model is None:
            request.pop("model")
        if models is not None:
            request["models"] = models
        if draft:
            request["draft"] = True
        if default_steps:
            request.pop("max_steps")
        if sources:
            request["sources"] = sources
        if briefing_files:
            request["briefing_files"] = briefing_files
        if briefing_sha256 is not None:
            request["briefing_sha256"] = normalize_sha256(briefing_files, briefing_sha256)
        if references:
            request["briefing_references"] = references
        human_id = current_user_id()
        if human_id is not None:
            request["human_user_id"] = human_id
        if working_directory not in (None, "."):
            request["working_directory"] = working_directory
        if session_directory is not None:
            request["session_directory"] = session_directory
        if tool_policy == "host":
            request["tool_policy"] = tool_policy
            # The caller selects the Host catalog policy, not its current
            # generated definitions. The selected catalog is saved on Session.
            request.pop("tools")
        if context_policy is not UNSET:
            from .context_policy import validate
            request["context_policy"] = validate(context_policy)
        if execution_target is not UNSET:
            from .execution_target import validate
            request["execution_target"] = execution_target = validate(execution_target)
        ident = None if session_id is None else validate_session_id(session_id)
        project = scope.get("project_id")
        replay_request = request
        if command_id:
            previous = self.store.one("SELECT operation,request,result FROM research_commands WHERE id=:id", {"id": command_id})
            if previous and previous["operation"] == "create_session":
                retained = json.loads(previous["request"])
                prior = dict(retained)
                if default_steps and prior.get("max_steps") is None:
                    # Older creation commands did not distinguish omission from null.
                    prior.pop("max_steps", None)
                if prior.get("tool_policy") == "host":
                    prior.pop("tools", None)
                if references and "briefing_references" not in prior and prior.get("goal") == goal + "\n\n" + reference_text(references):
                    prior.update(goal=goal, briefing_references=references)
                if prior == request:
                    replay_request = retained
                elif human_id is not None and prior == {key: value for key, value in request.items() if key != "human_user_id"}:
                    original = self.store.one("""SELECT human_user_id FROM research_messages
                        WHERE session_id=:session AND kind='original_goal' ORDER BY seq LIMIT 1""",
                        {"session": json.loads(previous["result"])["id"]})
                    if original and original["human_user_id"] in (None, human_id):
                        replay_request = retained
        verified = []
        if sources and not self.store.replay(command_id, "create_session", replay_request):
            if source_validator is None:
                raise ValueError("Goal sources require authenticated Universe validation")
            verified = source_validator({"scope": encode(scope)}, sources)
        with self.store.transaction(ident, command_id=command_id,
                                    owner=("session_create", identity("create")) if ident is None and not command_id else None,
                                    owners=[("project", project)] if project else ()):
            saved = self.store.replay(command_id, "create_session", replay_request)
            if saved:
                ident = saved["id"]
            else:
                selected_model, selected_models, defaults_revision = model, models, None
                if selected_model is None:
                    from .model_defaults import initial
                    selected_model, selected_models, defaults_revision = initial(self, scope["user_id"])
                if project:
                    self.lifecycle.ensure_active("project", project)
                while True:
                    if session_id is None:
                        ident = allocate_session_id(self.store)
                    if self.store.one("SELECT id FROM research_deleted_objects WHERE kind='session' AND id=:id", {"id": ident}):
                        raise ValueError("Session id is already retained by its lifecycle record")
                    directory = working_directory if working_directory is not None else (declared_root or f"Sessions/{ident}") + "/workspace"
                    parent = declared_root if declared_root is not None else standard_session_directory(ident, directory)
                    original_goal = initial_goal(goal, directory, briefing_files)
                    inserted = self.db.execute("""INSERT INTO research_sessions
                        (id,original_goal,goal_revision,scope,workspace_root,model,tools,mode,
                         instructions,max_steps,max_total_tokens,created_at,working_directory,session_directory,paused)
                        VALUES(:id,:goal,1,:scope,:workspace,:model,:tools,:mode,:instructions,:steps,:tokens,:created,:cwd,:parent,:paused)
                        ON CONFLICT(id) DO NOTHING RETURNING id""",
                        {"id": ident, "goal": original_goal, "scope": encode(scope), "workspace": workspace_root, "model": encode(selected_model),
                         "tools": encode(catalog), "mode": mode, "instructions": instructions, "steps": max_steps,
                         "tokens": max_total_tokens, "created": now(), "cwd": directory, "parent": parent, "paused":int(draft)}).fetchone()
                    if inserted:
                        break
                    if session_id is not None:
                        raise ValueError("Session id already exists")
                if selected_models is not None:
                    from .models import initialize_choices
                    initialize_choices(self, ident, selected_model, selected_models, defaults_revision=defaults_revision)
                if tool_policy == "host":
                    self.db.execute("INSERT INTO research_default_tools(session_id) VALUES(:id)", {"id": ident})
                if execution_target is not UNSET:
                    self.db.execute("UPDATE research_sessions SET execution_target=:target WHERE id=:id",
                                    {"target": encode(execution_target), "id": ident})
                if context_policy is not UNSET:
                    self.db.execute("""INSERT INTO research_context_policies(session_id,policy,revision)
                        VALUES(:session,:policy,1)""", {"session": ident, "policy": encode(context_policy)})
                self.db.execute("""INSERT INTO research_goals(session_id,revision,goal,reason,source_message_id,created_at)
                    VALUES(:id,1,:goal,:reason,NULL,:created)""",
                    {"id": ident, "goal": original_goal, "reason": "Original human request", "created": now()})
                self.metadata.initialize(ident)
                if original_goal.strip():
                    self.store.message(ident, "human", initial_message(original_goal, references), kind="original_goal", sources=verified)
                self.store.event(ident, "session_created", {"session_id": ident})
                from aros_research.step_explanations import initialize as initialize_explanations
                initialize_explanations(self, ident)
                from aros_research.guidance_trace import enqueue_current
                enqueue_current(self, ident)
                saved = {"id": ident, "directories": initial_directories(directory, parent)}
                if briefing_files:
                    briefing = (PurePosixPath(directory) / "briefing").as_posix()
                    if briefing not in saved["directories"]:
                        saved["directories"].append(briefing)
                self.store.remember(command_id, "create_session", request, saved)
        ensure_directory = getattr(self.gateway, "ensure_directory", None)
        if ensure_directory:
            # A retry completes the exact original layout after SQL was committed.
            for directory in saved.get("directories", [self.store.require("research_sessions", ident)["working_directory"]]):
                ensure_directory(directory)
        if sync_instruction_files:
            from aros_research.instruction_files import sync
            sync(self, ident)
        if include_snapshot:
            return self.snapshot(ident)
        return {"id": ident, "command_id": command_id}

    def start_loop(self, session_id, *, goal=None, mode=None, max_steps=UNSET, stage=None,
                    agent=None, phase=None, delivery=False, command_id=None, caller_run_id=None,
                    expected_domain_revision=None, include_snapshot=True):
        from aros_research.loop_work import coordinate, refresh
        with coordinate(self, session_id):
            if not self.db.in_transaction:
                refresh(self, session_id)
            result = self._start_loop(session_id, goal=goal, mode=mode, max_steps=max_steps, stage=stage,
                                      agent=agent, phase=phase, delivery=delivery,
                                      command_id=command_id, caller_run_id=caller_run_id,
                                      expected_domain_revision=expected_domain_revision)
            return self.snapshot(session_id) if include_snapshot else result

    def _start_loop(self, session_id, *, goal=None, mode=None, max_steps=UNSET, stage=None,
                    agent=None, phase=None, delivery=False, command_id=None, caller_run_id=None,
                    expected_domain_revision=None):
        from aros_research.loop_work import can_start, cancelled_handoff, check
        from aros_research.client import HarnessError
        from .execution_control import command_cursor, dispatch_controls, read
        request = dict(session_id=session_id, goal=goal, mode=mode)
        if expected_domain_revision is not None:
            if type(expected_domain_revision) is not int or expected_domain_revision < 0:
                raise ValueError("expected_domain_revision must be a nonnegative integer")
            request["expected_domain_revision"] = expected_domain_revision
        if max_steps is not UNSET:
            request["max_steps"] = max_steps
        from .loops import start_options
        request.update(start_options(agent, phase, delivery))
        if stage is not None:
            if stage not in {"research", "delivery"}:
                raise ValueError("Agent Loop stage must be research or delivery")
            request["stage"] = stage
        if command_id and max_steps is UNSET:
            previous = self.store.one("SELECT operation,request FROM research_commands WHERE id=:id", {"id": command_id})
            if previous and previous["operation"] == "start_loop":
                from aros_research.loop_compat import start_fields
                retained = start_fields(json.loads(previous["request"]))
                if retained.get("max_steps") is None and {key: value for key, value in retained.items() if key != "max_steps"} == request:
                    request = retained
        domain_revision = None
        observed_controls = None
        restarting = self.store.require("research_sessions", session_id)["cancelled"]
        if not self.store.replay(command_id, "start_loop", request) and (restarting or expected_domain_revision is not None):
            dispatch_controls(self, session_id)
            if self.store.one("""SELECT command_id FROM research_outbox WHERE session_id=:session
                    AND operation='domain_control' AND state='pending' LIMIT 1""", {"session": session_id}):
                raise HarnessError(503, {"code": "execution_control_pending", "message": "The earlier Session control is still pending"})
            observed_controls = command_cursor(self, session_id)
            actual_revision = read(self, session_id)["revision"]
            if expected_domain_revision is not None and actual_revision != expected_domain_revision:
                raise HarnessError(409, {"code": "execution_control_conflict", "message": "Session control changed before this Loop could start"})
            if restarting:
                domain_revision = actual_revision
        with self.store.transaction(session_id, command_id=command_id):
            check(self, session_id)
            if not self.store.replay(command_id, "start_loop", request):
                if observed_controls is not None and command_cursor(self, session_id) != observed_controls:
                    raise HarnessError(409, {"code": "execution_control_conflict", "message": "Session control changed before this Loop could start"})
                self.lifecycle.ensure_active("session", session_id)
                session = self.store.require("research_sessions", session_id)
                if self._pending_decisions(session_id):
                    raise ValueError("A consequential human decision is still pending")
                if self.store.one("SELECT id FROM research_loops WHERE session_id=:session AND status='active'", {"session": session_id}):
                    raise ValueError("This Session already has an active Loop")
                if not can_start(self, session_id, caller_run_id=caller_run_id):
                    source = "previous Loop" if session["current_loop"] else "initial discussion"
                    raise ValueError(f"The {source} still owns unfinished work or unobserved results; let it settle before starting another Loop")
                handoff = cancelled_handoff(self, session_id)
                if session["paused"]:
                    raise ValueError("Resume the explicitly paused Session before starting a Loop")
                mode = mode or session["mode"]
                if mode not in MODES:
                    raise ValueError("Unknown research mode")
                if mode != session["mode"]:
                    from .modes import change
                    change(self, session_id, mode=mode, reason="Selected the mode for the agreed research plan",
                           source={"kind": "loop_start"}, command_id=command_id)
                if goal is not None:
                    self._revise_goal(session, nonempty(goal, "goal"), "Human started a new Loop", None)
                    session = self.store.require("research_sessions", session_id)
                current_goal = self.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                    {"session":session_id,"revision":session["goal_revision"]})["goal"]
                nonempty(current_goal, "goal")
                count = self._step_count(session_id)
                available = None if session["max_steps"] is None else session["max_steps"] - count
                from .loops import create, completed_handoff
                prior_research = completed_handoff(self, session_id, research_only=True)
                next_stage = stage or ("delivery" if prior_research else "research")
                limit = available if max_steps in (UNSET, None) else max_steps
                if delivery and next_stage != "research":
                    raise ValueError("Only a research Loop can schedule a delivery")
                if available is not None and (available <= 0 or type(limit) is int and limit > available):
                    raise ValueError("Loop exceeds the remaining cumulative Step budget. "
                                     f"This Session has used {count} of {session['max_steps']} Steps.")
                if limit is not None and (type(limit) is not int or limit < 1):
                    raise ValueError("The Loop Step limit must be a positive integer")
                handoff = completed_handoff(self, session_id) or handoff
                ident = create(self, session, mode=mode, max_steps=limit, stage=next_stage,
                               agent=agent, phase=phase, delivery=delivery, handoff=handoff,
                               initiator_run_id=caller_run_id, expected_domain_revision=domain_revision)
                transition = {"handoff": handoff} if handoff is not None else {}
                if domain_revision is not None:
                    transition["expected_domain_revision"] = domain_revision
                    transition["domain_command_id"] = f"loop-domain-resume:{ident}"
                self.store.remember(command_id, "start_loop", request, {"id": ident, **transition})
            check(self, session_id)
            current_loop = self.store.require("research_sessions", session_id)["current_loop"]
        return {"id": session_id, "current_loop": current_loop}

    def _revise_goal(self, session, goal, reason, source_message_id, *, actor="human"):
        revision = session["goal_revision"] + 1
        if source_message_id:
            message = self.store.require("research_messages", source_message_id)
            if message["session_id"] != session["id"] or message["actor"] != actor:
                raise ValueError("A goal revision must cite its author in this Session")
        self.db.execute("""INSERT INTO research_goals(session_id,revision,goal,reason,source_message_id,created_at)
            VALUES(:session,:revision,:goal,:reason,:source,:created)""",
            {"session": session["id"], "revision": revision, "goal": goal, "reason": reason,
             "source": source_message_id, "created": now()})
        self.db.execute("UPDATE research_sessions SET goal_revision=:revision WHERE id=:session", {"revision": revision, "session": session["id"]})
        self.store.event(session["id"], "goal_revised", {"revision": revision, "reason": reason, "actor": actor})
        from aros_research.guidance_trace import enqueue_goal
        enqueue_goal(self, session["id"], revision)

    def revise_goal(self, session_id, goal, *, reason, expected_revision, source_message_id=None, command_id=None, include_snapshot=True, author="human"):
        nonempty(goal, "goal")
        nonempty(reason, "reason")
        request = dict(session_id=session_id, goal=goal, reason=reason, expected_revision=expected_revision,
                       source_message_id=source_message_id)
        with self.store.transaction(session_id, command_id=command_id):
            if not self.store.replay(command_id, "revise_goal", request):
                session = self.store.require("research_sessions", session_id)
                if expected_revision != session["goal_revision"]:
                    raise ValueError("Goal changed; read its current revision")
                self._revise_goal(session, goal, reason, source_message_id)
                mid = self.store.message(session_id, author, [{"type": "text", "text": goal}],
                                         kind="goal_revision", source_message_id=source_message_id)
                self._deliver_message(mid)
                self.store.remember(command_id, "revise_goal", request, {"revision": expected_revision + 1})
        return self.snapshot(session_id) if include_snapshot else {"id": session_id}

    def _step_count(self, session_id):
        return self.db.execute("SELECT COUNT(*) FROM research_steps WHERE session_id=:session", {"session": session_id}).fetchone()[0]

    def _pending_decisions(self, session_id):
        return self.store.all("SELECT * FROM research_decisions WHERE session_id=:session AND status='pending'", {"session": session_id})

    def control_status(self, session_id):
        from .status import control_view
        command = self.store.one(f"""SELECT command_id,{json_text(self.db.dialect, 'payload', 'action')} AS action,
            state AS control_state,created_at AS requested_at,error AS control_error FROM research_outbox
            WHERE session_id=:session AND operation='domain_control' ORDER BY seq DESC LIMIT 1""",
            {"session": session_id})
        return control_view(command) if command else None

    def _usage(self, session_id, *, runs=None):
        rows = runs if runs is not None else self.store.all(
            "SELECT id,usage FROM research_runs WHERE session_id=:session", {"session": session_id})
        totals = {key: 0 for key in ("input_tokens", "output_tokens", "total_tokens")}
        known = {key: True for key in totals}
        known_totals = {key: 0 for key in totals}
        unknown = []
        unknown_attempts, in_flight = [], []
        cache = {"known_cache_read_tokens": None, "known_cache_write_tokens": None}
        cache_unknown = {"cache_read_unknown_attempt_count": 0, "cache_write_unknown_attempt_count": 0}
        for row in rows:
            usage = (row["usage"] if runs is not None else json.loads(row["usage"])) if row["usage"] else {}
            if usage.get("total_tokens") is None:
                unknown.append(row["id"])
            unknown_attempts.extend(usage.get("unknown_attempt_ids", []))
            in_flight.extend(usage.get("in_flight_attempt_ids", []))
            for key in cache:
                if usage.get(key) is not None:
                    cache[key] = (cache[key] or 0) + usage[key]
            for key in cache_unknown:
                if cache_unknown[key] is not None and usage.get(key) is not None:
                    cache_unknown[key] += usage[key]
                else:
                    cache_unknown[key] = None
            for key in totals:
                known_totals[key] += usage.get("known_" + key, usage.get(key)) or 0
                if usage.get(key) is not None:
                    totals[key] += usage[key]
                else:
                    known[key] = False
        return {**{key: value if known[key] else None for key, value in totals.items()},
                **{"known_" + key: value for key, value in known_totals.items()},
                **cache, **{key: value for key, value in cache_unknown.items() if value is not None},
                "unknown_runs": unknown,
                "unknown_attempt_ids": unknown_attempts, "in_flight_attempt_ids": in_flight,
                "run_count": len(rows)}

    def _status(self, session_id):
        from .status import session_status_sql
        return self.store.one(f"SELECT {session_status_sql(self)} AS status FROM research_sessions s WHERE s.id=:session",
                              {"session": session_id})["status"]

    def context_state(self, session_id):
        """Context inputs only; do not recursively load historical Run payloads."""
        session = decoded(self.store.require("research_sessions", session_id), "scope", "model", "tools", "execution_target")
        from .context_policy import configuration
        session["context_policy"] = configuration(self, session_id)["context_policy"]
        from aros_research.history import inherited
        session["inherited_context"] = inherited(self, session_id)
        goal = self.store.one("""SELECT g.goal,g.reason,g.source_message_id,m.actor FROM research_goals g
            LEFT JOIN research_messages m ON m.id=g.source_message_id AND m.session_id=g.session_id
            WHERE g.session_id=:session AND g.revision=:revision""",
            {"session": session_id, "revision": session["goal_revision"]})
        session["goal"] = goal.pop("goal")
        session["goal_source"] = goal
        session["loops"] = self.store.all("SELECT * FROM research_loops WHERE session_id=:session ORDER BY ordinal", {"session": session_id})
        session["steps"] = [decoded(row, "meta_trace", "artifacts") for row in self.store.all(
            "SELECT id,loop_id,ordinal,role,phase,status,run_id,meta_trace,artifacts,created_at,committed_at FROM research_steps WHERE session_id=:session ORDER BY ordinal", {"session": session_id})]
        session["conversation"] = [decoded(row, "content") for row in self.store.all(
            "SELECT * FROM research_messages WHERE session_id=:session ORDER BY seq", {"session": session_id})]
        from .decisions import annotate
        annotate(self, session_id, session["conversation"], for_model=True)
        session["pending_human_message_ids"] = [row["message_id"] for row in self.store.all(
            "SELECT message_id FROM research_replies WHERE session_id=:session AND state IN ('pending','awaiting','needs_attention')",
            {"session": session_id})]
        session["spirit_memory"] = decoded(self.store.one("SELECT * FROM research_spirit_memory WHERE session_id=:session ORDER BY revision DESC LIMIT 1", {"session": session_id}), "content", "artifacts", "source_cut")
        session["usage"] = self._usage(session_id)
        session["budget"] = {"max_steps": session["max_steps"], "steps_used": len(session["steps"]),
            "steps_remaining": None if session["max_steps"] is None else max(0, session["max_steps"] - len(session["steps"])),
            "max_total_tokens": session["max_total_tokens"], "known_tokens_used": session["usage"]["known_total_tokens"]}
        return session

    def snapshot(self, session_id):
        # A read transaction prevents a mixed-generation snapshot across tables.
        from aros_research import outputs

        with self.db.transaction() if not self.db.in_transaction else nullcontext():
            session = decoded(self.store.require("research_sessions", session_id), "scope", "model", "tools", "execution_target")
            from .context_policy import configuration
            session["context_policy"] = configuration(self, session_id)["context_policy"]
            goals = self.store.all("SELECT * FROM research_goals WHERE session_id=:session ORDER BY revision", {"session": session_id})
            loops = self.store.all("SELECT * FROM research_loops WHERE session_id=:session ORDER BY ordinal", {"session": session_id})
            steps = [outputs.step(decoded(row, "meta_trace", "artifacts", "checkpoint")) for row in
                     self.store.all("SELECT * FROM research_steps WHERE session_id=:session ORDER BY ordinal", {"session": session_id})]
            runs = [decoded(row, "spec", "snapshot", "usage", "checkpoint") for row in
                    self.store.all("SELECT r.*,c.checkpoint FROM research_runs r LEFT JOIN research_run_contexts c ON c.run_id=r.id WHERE r.session_id=:session ORDER BY r.created_at,r.id", {"session": session_id})]
            conversation = [decoded(row, "content") for row in self.store.all(
                "SELECT * FROM research_messages WHERE session_id=:session ORDER BY seq", {"session": session_id})]
            conversation = outputs.messages(self, conversation)
            from aros_research.spirit.publication_view import messages as published_messages
            conversation = published_messages(self, conversation)
            from .decisions import records as decision_records
            decisions = decision_records(self, self.store.all(
                "SELECT * FROM research_decisions WHERE session_id=:session ORDER BY created_at,id", {"session": session_id}))
            memory = decoded(self.store.one("SELECT * FROM research_spirit_memory WHERE session_id=:session ORDER BY revision DESC LIMIT 1", {"session": session_id}), "content", "artifacts", "source_cut")
            usage = self._usage(session_id)
            session.update(goal=goals[-1]["goal"], goal_versions=goals, loops=loops, steps=steps, runs=runs,
                           conversation=conversation, decisions=decisions, spirit_memory=memory, usage=usage,
                           status=self._status(session_id),
                           last_event_seq=self.db.execute("SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session", {"session": session_id}).fetchone()[0],
                           budget={"max_steps": session["max_steps"], "steps_used": len(steps),
                                   "steps_remaining": None if session["max_steps"] is None else max(0, session["max_steps"] - len(steps)),
                                   "max_total_tokens": session["max_total_tokens"],
                                   "known_tokens_used": usage["known_total_tokens"]})
            from .status import activity
            session.update(activity(self, [session_id])[session_id])
            session.update(self.metadata.get(session_id))
            session["lifecycle"] = self.lifecycle.get("session", session_id)
            session.update(deleted_at=session["lifecycle"]["deleted_at"], lifecycle_revision=session["lifecycle"]["revision"])
            from .modes import view as mode_view
            session["mode_selection"] = mode_view(self, session_id)
            from aros_research.workspace_layout import context_locations
            session["file_locations"] = context_locations(session["working_directory"], session["session_directory"], session_id=session_id)
        from .execution_control import detail
        return detail(self, session)

    def list_sessions(self, scope=None, *, status=None, limit=100, cursor=None, query=None, page=False, archive="active", life="active",
                      project_filter="all"):
        from aros_research.session_metadata import LIST_COLUMNS, LIST_JOIN, TITLE_SQL, listing_condition
        from aros_research.lifecycle import listing_condition as life_condition
        if not 1 <= limit <= 1000:
            raise ValueError("limit must be between 1 and 1000")
        if project_filter not in ("all", "unassigned"):
            raise ValueError("project_filter must be all or unassigned")
        if project_filter == "unassigned" and (scope or {}).get("project_id"):
            raise ValueError("project_filter=unassigned cannot select a project_id")
        conditions, values = [listing_condition(archive), life_condition("session", life)], {}
        if project_filter == "unassigned":
            conditions.append(f"{json_text(self.db.dialect, 's.scope', 'project_id')} IS NULL")
        for key, value in (scope or {}).items():
            if key not in {"user_id", "workspace_id", "project_id"}:
                raise ValueError("Unknown scope field")
            if key == "project_id" and project_filter == "unassigned":
                continue
            conditions.append(f"{json_text(self.db.dialect, 's.scope', key)}=:scope_{key}")
            values[f"scope_{key}"] = value
        if cursor:
            try:
                created_at, ident = json.loads(base64.urlsafe_b64decode(cursor.encode()))
                if not isinstance(created_at, str) or not isinstance(ident, str):
                    raise ValueError()
            except (ValueError, TypeError, UnicodeError) as exc:
                raise ValueError("Invalid Session cursor") from exc
            conditions.append("(s.created_at < :created OR (s.created_at = :created AND s.id > :id))")
            values.update(created=created_at, id=ident)
        if query:
            term = "%" + query.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_") + "%"
            conditions.append(f"(LOWER(s.id) LIKE LOWER(:term) ESCAPE '\\' OR LOWER(s.original_goal) LIKE LOWER(:term) ESCAPE '\\' OR LOWER(g.goal) LIKE LOWER(:term) ESCAPE '\\' OR LOWER({TITLE_SQL}) LIKE LOWER(:term) ESCAPE '\\')")
            values["term"] = term
        from .status import session_status_sql, activity
        sql = f"""SELECT s.id,s.original_goal,s.goal_revision,s.scope,s.mode,s.created_at,s.current_loop,
          g.goal, s.max_steps, {LIST_COLUMNS}, ld.deleted_at, COALESCE(ld.revision,0) AS lifecycle_revision,
          (SELECT COUNT(*) FROM research_steps st WHERE st.session_id=s.id) AS steps_used,
          (SELECT COALESCE(MAX(seq),0) FROM research_events e WHERE e.session_id=s.id) AS last_event_seq,
          {session_status_sql(self)} AS status
          FROM research_sessions s JOIN research_goals g ON g.session_id=s.id AND g.revision=s.goal_revision {LIST_JOIN}
          LEFT JOIN research_deleted_objects ld ON ld.kind='session' AND ld.id=s.id"""
        if conditions:
            sql += " WHERE " + " AND ".join(conditions)
        sql = "SELECT * FROM (" + sql + ") AS sessions"
        if status:
            sql += " WHERE status=:status"
            values["status"] = status
        sql += " ORDER BY created_at DESC,id LIMIT :limit"
        values["limit"] = limit + int(page)
        with self.db.transaction() if not self.db.in_transaction else nullcontext():
            items = [decoded(row, "scope") for row in self.store.all(sql, values)]
            next_cursor = None
            if len(items) > limit:
                items = items[:limit]
                next_cursor = base64.urlsafe_b64encode(encode([items[-1]["created_at"], items[-1]["id"]]).encode()).decode()
            current = activity(self, [item["id"] for item in items])
            for item in items:
                item["archived"] = bool(item["archived"])
                item.update(current[item["id"]])
        from .execution_control import details
        details(self, items)
        return {"items": items, "next_cursor": next_cursor} if page else items

    def pending_sessions(self):
        from aros_research.spirit.boundary import UNPREPARED, attention_sql
        from .loops import handoff_candidates_sql, handoff_pending_sql
        return [row["id"] for row in self.store.all(f"""WITH {handoff_candidates_sql(self.db.dialect)}, pending AS (
          SELECT o.session_id AS id FROM research_outbox o
            WHERE o.state='pending' AND o.operation!='trace_export'
          UNION
          SELECT b.session_id FROM research_budget_groups b WHERE b.revision>b.synced_revision
          UNION
          SELECT r.session_id FROM research_runs r JOIN research_sessions s ON s.id=r.session_id
            WHERE s.cancelled=1 AND r.consumed=0
          UNION
          SELECT r.session_id FROM research_runs r JOIN research_sessions s ON s.id=r.session_id
            WHERE s.paused=0 AND s.cancelled=0 AND r.kind!='auxiliary' AND r.consumed=0
          UNION
          SELECT q.session_id FROM research_replies q JOIN research_sessions s ON s.id=q.session_id
            WHERE s.paused=0 AND s.cancelled=0 AND q.state IN ('pending','awaiting')
          UNION
          SELECT s.id FROM research_sessions s WHERE s.paused=0 AND s.cancelled=0 AND {UNPREPARED}
          UNION
          SELECT s.id FROM research_sessions s WHERE s.paused=0 AND s.cancelled=0
            AND {handoff_pending_sql(self.db.dialect, reviews='handoff_reviews')}
          UNION
          SELECT s.id FROM research_sessions s WHERE s.paused=0 AND s.cancelled=0
            AND EXISTS(SELECT 1 FROM research_loops c WHERE c.session_id=s.id AND c.status='active')
            AND NOT {attention_sql(self)}
            AND NOT EXISTS(SELECT 1 FROM research_decisions d WHERE d.session_id=s.id AND d.status='pending')
            AND NOT EXISTS(SELECT 1 FROM research_steps t WHERE t.session_id=s.id AND t.status='needs_attention'))
          SELECT s.id FROM research_sessions s JOIN pending p ON p.id=s.id ORDER BY s.created_at,s.id""")]

    def events(self, session_id, after=0, limit=200):
        from aros_research.loop_compat import EVENTS, metadata
        if after < 0 or not 1 <= limit <= 1000:
            raise ValueError("Invalid cursor or page size")
        self.store.require("research_sessions", session_id)
        return [{**row, "kind": EVENTS.get(row["kind"], row["kind"]), "data": metadata(json.loads(row["data"]))}
                for row in self.store.all(
            "SELECT seq,kind,data,created_at FROM research_events WHERE session_id=:session AND seq>:after ORDER BY seq LIMIT :limit",
            {"session": session_id, "after": after, "limit": limit})]

    def message(self, session_id, text, *, actor="human", recipient=None, command_id=None,
                sources=None, source_validator=None):
        from aros_research.knowledge.human_sources import normalize
        sources = normalize(sources)
        validate_actor(actor, human=True)
        if recipient is not None:
            validate_actor(recipient)
        if not sources:
            nonempty(text, "message")
        elif actor != "human" or not isinstance(text, str):
            raise ValueError("Only human messages can attach Knowledge sources")
        request = dict(session_id=session_id, text=text, actor=actor, recipient=recipient)
        if sources:
            request["sources"] = sources
        from aros_research.human_identity import current_user_id
        human_id = current_user_id() if actor == "human" else None
        if human_id is not None:
            request["human_user_id"] = human_id
        replay_request = request
        if command_id and human_id is not None:
            previous = self.store.one("SELECT operation,request,result FROM research_commands WHERE id=:id", {"id": command_id})
            legacy = {key: value for key, value in request.items() if key != "human_user_id"}
            if previous and previous["operation"] == "message" and json.loads(previous["request"]) == legacy:
                old_message = self.store.require("research_messages", json.loads(previous["result"])["id"])
                if old_message["human_user_id"] is None:
                    replay_request = legacy
        verified = []
        if sources:
            saved = self.store.replay(command_id, "message", replay_request)
            if saved:
                return decoded(self.store.require("research_messages", saved["id"]), "content")
            if source_validator is None:
                raise ValueError("Message sources require authenticated Universe validation")
            verified = source_validator(self.store.require("research_sessions", session_id), sources)
        with self.store.transaction(session_id, command_id=command_id):
            self.store.require("research_sessions", session_id)
            saved = self.store.replay(command_id, "message", replay_request)
            if saved:
                mid = saved["id"]
            else:
                mid = self.store.message(session_id, actor, [{"type": "text", "text": text}], recipient=recipient,
                                         sources=verified)
                self._deliver_message(mid)
                self.store.remember(command_id, "message", request, {"id": mid})
        return decoded(self.store.require("research_messages", mid), "content")

    def communication(self, session_id, text, *, actor, command_id=None):
        return self.message(session_id, text, actor=actor, command_id=command_id)

    def _deliver_message(self, message_id, *, source_run_id=None, observations=None, exclude_run_ids=(), reuse=False, in_reply_to=None):
        from aros_research.knowledge.human_sources import content as message_content
        message = decoded(self.store.require("research_messages", message_id), "content")
        delivery_id = f"{message_id}:result:{source_run_id}" if reuse else message_id
        condition = "session_id=:session AND consumed=0 AND kind IN ('core','spirit','branch','dialogue')"
        params = {"session": message["session_id"]}
        parallel_source = None
        # A mode notice follows the same route as the selection that prompted it.
        # A revised goal still applies to every active Main.
        if message["kind"] == "mode_revision" or (message["actor"] == "human" and message["kind"] != "goal_revision"):
            from aros_research.spirit.routing import reply_route
            current, plan = reply_route(self, message["session_id"], message["recipient"])
            if current is None:
                return
            condition += " AND (id=:main OR id=:reply)"
            params.update(main=current["id"], reply=plan.get("run_id"))
            if message["kind"] == "communication" and (plan["kind"] == "branch" or plan.get("branch_id")):
                parallel_source = current["id"]
        observation_text = None
        for run in self.store.all(f"SELECT id,actor,status FROM research_runs WHERE {condition}", params):
            if run["status"] in TERMINAL or run["id"] == source_run_id or run["id"] in exclude_run_ids:
                continue
            if source_run_id is None and run["actor"] == message["actor"] and message["kind"] != "goal_revision":
                continue
            if message["recipient"] not in (None, run["actor"]):
                continue
            author = message["actor"]
            if author == "human" and message.get("human_user_id"):
                author += " " + encode({"user_id": message["human_user_id"]})
            tools = []
            if not reuse and message.get("sources"):
                spec = self.store.one("SELECT spec FROM research_runs WHERE id=:id", {"id": run["id"]})
                tools = json.loads(spec["spec"]).get("tools") or []
            content = ([{"type": "text", "text": "Additional observations for the previously published message."}]
                       if reuse else [{"type": "text", "text": f"Session message from {author} ({message['kind']})"},
                                      *message_content(message, tools=tools)])
            if in_reply_to:
                from .active_numbers import short_ref
                from .decisions import prompt
                content[0]["text"] += f" in reply to #{short_ref(in_reply_to)} " + encode(prompt(in_reply_to))
            if run["id"] == parallel_source:
                content[0]["text"] += ". A dialogue branch handles the reply. Apply any corrections here without replying twice."
            if (observations and message["kind"] == "branch_result"
                    and any(item["message_id"] == message["source_message_id"] for item in observations["messages"])):
                # The branch's final message is already present in the observations below.
                content = content[:1]
            wire = {"message_id": f"{delivery_id}:{run['id']}", "role": "user", "content": content}
            if source_run_id and observations is not None:
                if observation_text is None:
                    from aros_research.spirit.observations import model_messages
                    from aros_research.context.native_source import reference
                    refs = [reference({**observations, "message_id": item["message_id"]})
                            for item in observations.get("messages", [])]
                    observation_text = (
                        "These operations already occurred; do not replay them. "
                        "Their observations do not commit a research Step.\n" +
                        encode({"messages": model_messages(observations, read_refs=refs)}))
                wire["content"].append({"type": "text", "text": observation_text})
            self.store.enqueue(message["session_id"], run["id"], "input", wire, f"input:{run['id']}:{delivery_id}")

    def request_decision(self, session_id, question, options, *, actor, questions=None, step_id=None,
                         run_id=None, tool_call_id=None, command_id=None, inquiry=False):
        from .decisions import questions as question_list, read as read_decision
        validate_actor(actor)
        nonempty(question, "question")
        if not isinstance(options, list) or any(not isinstance(item, str) or not item.strip() for item in options):
            raise ValueError("options must be a list of nonempty choices")
        questions = question_list(questions)
        command_id = command_id or (f"active:{run_id}:{tool_call_id}" if tool_call_id else None)
        request = dict(session_id=session_id, question=question, options=options, actor=actor,
                       step_id=step_id, run_id=run_id, tool_call_id=tool_call_id)
        if inquiry:
            request["inquiry"] = True
        if questions is not None:
            request["questions"] = questions
        with self.store.transaction(session_id, command_id=command_id):
            saved = self.store.replay(command_id, "decision", request)
            if saved:
                ident = saved["id"]
            else:
                session = self.store.require("research_sessions", session_id)
                if run_id:
                    run = self.store.require("research_runs", run_id)
                    if run["session_id"] != session_id or run["actor"] != actor:
                        raise ValueError("Decision actor and Session must match the owning Run")
                    step_id = step_id or run["step_id"]
                if step_id and self.store.require("research_steps", step_id)["session_id"] != session_id:
                    raise ValueError("Step belongs to another Session")
                ident = identity("decision")
                self.db.execute("""INSERT INTO research_decisions
                    (id,session_id,actor,step_id,run_id,tool_call_id,question,options,questions,goal_revision,status,created_at)
                    VALUES(:id,:session,:actor,:step,:run,:call,:question,:options,:questions,:revision,:status,:created)""",
                    {"id": ident, "session": session_id, "actor": actor, "step": step_id, "run": run_id,
                     "call": tool_call_id, "question": question, "options": encode(options),
                     "questions": encode(questions) if questions is not None else None,
                     "revision": session["goal_revision"], "created": now(), "status": "open" if inquiry else "pending"})
                mid = self.store.message(session_id, actor, [{"type": "text", "text": question}],
                    kind="decision_request", step_id=step_id, source_run_id=run_id, source_tool_call_id=tool_call_id)
                self.store.event(session_id, "decision_requested", {"decision_id": ident, "actor": actor, "message_id": mid,
                    **({"inquiry": True} if inquiry else {})})
                self.store.remember(command_id, "decision", request, {"id": ident})
        return read_decision(self, ident)

    def resolve_decision(self, decision_id, answer=None, *, answers=None, command_id=None):
        from .decisions import read as read_decision, response
        original = decoded(self.store.require("research_decisions", decision_id), "questions")
        if answers is not None:
            additional = answer
            answer, answers = response(original["questions"], answers)
            if additional is not None:
                if not isinstance(additional, str):
                    raise ValueError("human answer must be text")
                if additional.strip() and additional != answer:
                    answer += "\n\n" + additional
        nonempty(answer, "human answer")
        request = dict(decision_id=decision_id, answer=answer)
        if answers is not None:
            request["answers"] = answers
        from aros_research.human_identity import current_user_id
        human_id = current_user_id()
        if human_id is not None:
            request["human_user_id"] = human_id
        session_id = original["session_id"]
        with self.store.transaction(session_id, command_id=command_id):
            replay_request = request
            if command_id and human_id is not None:
                old = self.store.one("SELECT operation,request,result FROM research_commands WHERE id=:id", {"id": command_id})
                legacy = {key: value for key, value in request.items() if key != "human_user_id"}
                if old and old["operation"] == "resolve_decision" and old["request"] == encode(legacy):
                    # The original event links an old receipt to its authored answer, not matching prose.
                    decision_key = json_text(self.db.dialect, "e.data", "decision_id")
                    message_key = json_text(self.db.dialect, "e.data", "message_id")
                    reply = self.store.one(f"""SELECT m.human_user_id FROM research_events e
                        JOIN research_messages m ON m.id={message_key}
                        WHERE e.session_id=:session AND e.kind='decision_resolved' AND {decision_key}=:decision
                        ORDER BY e.seq LIMIT 1""", {"session": session_id, "decision": decision_id})
                    if reply and reply["human_user_id"] in (None, human_id):
                        replay_request = legacy
            if not self.store.replay(command_id, "resolve_decision", replay_request):
                decision = read_decision(self, decision_id)
                if decision["status"] == "withdrawn":
                    raise ValueError("This decision was withdrawn; it has no human answer")
                if decision["status"] not in ("pending", "open"):
                    if decision["answer"] != answer or decision["answers"] != answers:
                        raise ValueError("Decision already answered; send a new correction")
                else:
                    self.db.execute("UPDATE research_decisions SET status='resolved',answer=:answer,answers=:answers,resolved_at=:resolved WHERE id=:id",
                                    {"answer": answer, "answers": encode(answers) if answers is not None else None,
                                     "resolved": now(), "id": decision_id})
                    mid = self.store.message(decision["session_id"], "human", [{"type": "text", "text": answer}],
                                             kind="decision_reply", step_id=decision["step_id"])
                    if decision["status"] == "open":
                        # The question already returned its receipt. Its answer belongs to the active Main.
                        self._deliver_message(mid, in_reply_to=decision)
                    elif decision["tool_call_id"]:
                        asked_by_session = self.store.one("SELECT id FROM research_commands WHERE id=:id",
                            {"id": f"session-decision:{decision['run_id']}:{decision['tool_call_id']}"})
                        from .active_numbers import short_ref
                        result = tool_result(decision["tool_call_id"], {"decision_id": short_ref(decision),
                            "status": "resolved", "human_response": answer,
                            **({"answers": answers} if answers is not None else {}),
                            "goal_revision_at_request": decision["goal_revision"],
                            **({"instruction": "The person has answered; nothing is scheduled yet. If the answer "
                                "allows it, call session again with the same action and this decision_id."}
                               if asked_by_session else {})})
                        self.store.enqueue(decision["session_id"], decision["run_id"], "tool_result", result, f"decision-result:{decision_id}")
                    else:
                        self._deliver_message(mid)
                        if decision["step_id"]:
                            self.db.execute("UPDATE research_steps SET status='continuation_ready' WHERE id=:id AND status='waiting_for_human'", {"id": decision["step_id"]})
                    self.store.event(decision["session_id"], "decision_resolved", {"decision_id": decision_id, "message_id": mid})
                self.store.remember(command_id, "resolve_decision", request, {"id": decision_id})
        return read_decision(self, decision_id)

    def withdraw_decision(self, decision_id, *, reason, command_id):
        from .decisions import withdraw
        return withdraw(self, decision_id, reason=reason, command_id=command_id)

    def handle_active(self, session_id, arguments, *, actor, run_id, tool_call_id):
        run = self.store.require("research_runs", run_id)
        if run["session_id"] != session_id or run["actor"] != actor:
            raise ValueError("Use the actual Run's actor and Session")
        from .active_numbers import numbers, short_ref
        command = f"active:{run_id}:{tool_call_id}"
        mode = arguments.get("mode")
        if "inquiry_id" in arguments:
            from .decisions import require_inquiry
            if mode != "decision" or set(arguments) != {"mode", "inquiry_id"}:
                raise ValueError("Use only mode=decision and inquiry_id to wait on the original question")
            return require_inquiry(self, run, tool_call_id, arguments["inquiry_id"])
        if mode == "communication":
            from aros_research.spirit.publication import publish_active
            message = publish_active(self, run, tool_call_id, arguments.get("message"))
            ref = str(numbers(self, session_id).get(message["id"], message["id"]))
            if run["kind"] == "spirit" and run["step_id"]:
                from aros_research.spirit.boundary import _review
                if (_review(self, run_id) or {}).get("routing"):
                    return {"status": "completed", "result": tool_result(tool_call_id, {
                        "status": "recorded", "published_message_id": ref})}
            return {"status": "completed", "result": tool_result(tool_call_id, {
                "status": "recorded", "published_message_id": ref,
                "final_response": {
                    **({} if run["kind"] == "core" else {"Method": "Spirit-Response" if actor == "SessionSpirit" else "Main-Response"}),
                    "published_message_id": ref, "message": ""},
                "instruction": "This message is already visible to the human; this publication receipt "
                    "needs no acknowledgement. When this Run's work is complete, return the final response "
                    "directly as assistant output, not through another active call. Include published_message_id "
                    "and omit message or leave it empty to reuse this answer. "
                    "Use message only for new human-facing content. Retain all required research fields, "
                    "including the full Meta-Trace for a Core Step."})}
        if mode in ("inquiry", "decision", "decision_request"):
            decision = self.request_decision(session_id, arguments.get("message"), arguments.get("options", []),
                actor=actor, questions=arguments.get("questions"), run_id=run_id,
                tool_call_id=tool_call_id, command_id=command, inquiry=mode == "inquiry")
            if mode == "inquiry":
                return {"status": "completed", "result": tool_result(tool_call_id, {
                    "status": "published", "inquiry_id": short_ref(decision),
                    "published_message_id": short_ref(decision),
                    "instruction": "Continue research. An optional reply will arrive as a Session message."})}
            return {"status": "waiting_for_human", "decision": decision}
        raise ValueError("active supports communication, inquiry or decision")

    def handle_session(self, session_id, arguments, *, actor, run_id, tool_call_id):
        from aros_research.spirit.control import handle_session
        return handle_session(self, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)

    def advance(self, session_id, *, include_snapshot=True, observe_runs=True):
        from .dispatch import advance
        return advance(self, session_id, include_snapshot=include_snapshot, observe_runs=observe_runs)

    def pause(self, session_id, *, command_id=None, include_snapshot=True):
        return self._control(session_id, "pause", command_id, include_snapshot=include_snapshot)

    def resume(self, session_id, *, command_id=None, expected_domain_revision=None, include_snapshot=True):
        return self._control(session_id, "resume", command_id, expected_domain_revision=expected_domain_revision,
                             include_snapshot=include_snapshot)

    def cancel(self, session_id, *, command_id=None, include_snapshot=True):
        return self._control(session_id, "cancel", command_id, include_snapshot=include_snapshot)

    def _queue_domain_control(self, session, action, command_id, *, expected_revision=None):
        payload = {"scope": json.loads(session["scope"]), "action": action, "loop_id": session["current_loop"]}
        if expected_revision is not None:
            payload["expected_revision"] = expected_revision
        self.store.enqueue(session["id"], None, "domain_control",
                           payload, command_id)

    def _control(self, session_id, operation, command_id, *, expected_domain_revision=None, include_snapshot=True):
        request = dict(session_id=session_id)
        if expected_domain_revision is not None:
            if type(expected_domain_revision) is not int or expected_domain_revision < 0:
                raise ValueError("expected_domain_revision must be a nonnegative integer")
            request["expected_domain_revision"] = expected_domain_revision
        domain_command = None
        with self.store.transaction(session_id, command_id=command_id):
            saved = self.store.replay(command_id, operation, request)
            if saved:
                domain_command = saved.get("domain_command_id")
            else:
                if operation == "resume":
                    self.lifecycle.ensure_active("session", session_id)
                session = self.store.require("research_sessions", session_id)
                if operation == "resume":
                    current_goal = self.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                        {"session":session_id,"revision":session["goal_revision"]})["goal"]
                    if not current_goal.strip():
                        raise ValueError("Set a research goal before resuming this draft")
                if operation != "cancel" and session["cancelled"]:
                    raise ValueError("A cancelled Session is not resumed implicitly; explicitly start a new Loop")
                if operation != "resume":
                    self.db.execute("UPDATE research_sessions SET paused=:paused,cancelled=:cancelled WHERE id=:id",
                        {"paused": int(operation == "pause"), "cancelled": int(operation == "cancel"), "id": session_id})
                domain_command = command_id or identity("domain_" + operation)
                self._queue_domain_control(session, operation, domain_command, expected_revision=expected_domain_revision)
                if operation == "cancel":
                    self.db.execute("""UPDATE research_outbox SET operation='reconcile_create',
                        error='Session cancelled; inspect but do not replay an old Run creation'
                        WHERE session_id=:session AND operation='create' AND state='pending'""", {"session": session_id})
                    self.db.execute("UPDATE research_loops SET status='cancelled' WHERE session_id=:session AND status='active'", {"session": session_id})
                    self.db.execute("UPDATE research_steps SET status='cancelled' WHERE session_id=:session AND status!='committed'", {"session": session_id})
                self.store.event(session_id, operation, {"source": "human", "command_id": domain_command})
                result = {"id": session_id, "domain_command_id": domain_command}
                if expected_domain_revision is not None:
                    result["expected_domain_revision"] = expected_domain_revision
                self.store.remember(command_id, operation, request, result)
        if operation == "resume" and not self.db.in_transaction:
            from .execution_control import dispatch_controls
            dispatch_controls(self, session_id, raise_for=domain_command)
        return self.snapshot(session_id) if include_snapshot else {"id": session_id}

    def retry_step(self, session_id, *, instruction="", command_id=None, include_snapshot=True):
        request = dict(session_id=session_id, instruction=instruction)
        with self.store.transaction(session_id, command_id=command_id):
            if not self.store.replay(command_id, "retry_step", request):
                self.lifecycle.ensure_active("session", session_id)
                step = self.store.one("SELECT * FROM research_steps WHERE session_id=:session AND status IN ('needs_attention','continuation_ready')", {"session": session_id})
                if not step:
                    from aros_research.spirit.boundary import request_retry
                    step_id = request_retry(self, session_id)
                    if step_id is None:
                        raise ValueError("No recoverable Step or terminal Spirit judgment needs continuation")
                else:
                    step_id = step["id"]
                    self.db.execute("UPDATE research_steps SET status='continuation_ready' WHERE id=:id", {"id": step_id})
                if instruction:
                    self.store.message(session_id, "human", [{"type": "text", "text": instruction}])
                if step:
                    self.store.event(session_id, "step_continuation_requested", {"step_id": step_id})
                self.store.remember(command_id, "retry_step", request, {"step_id": step_id})
        return self.snapshot(session_id) if include_snapshot else {"id": session_id}

    def observe_related_run(self, snapshot, actor="auxiliary"):
        from .dispatch import observe_related_run
        return observe_related_run(self, snapshot, actor)

    def spirit(self, session_id, task="", *, command_id=None):
        from aros_research.spirit.dialogue import spirit
        return spirit(self, session_id, task, command_id=command_id)

    def capture_snapshot(self, run_id):
        from aros_research.spirit.dialogue import capture_snapshot
        return capture_snapshot(self, run_id)

    def branch(self, session_id, run_id, prompt, *, command_id=None):
        from aros_research.spirit.dialogue import branch
        return branch(self, session_id, run_id, prompt, command_id=command_id)

    def merge_branch(self, branch_id, *, command_id=None):
        from aros_research.spirit.dialogue import merge_branch
        return merge_branch(self, branch_id, command_id=command_id)

    def response_to_message(self, session_id, message_id, command_id=None):
        from aros_research.spirit.dialogue import response_to_message
        return response_to_message(self, session_id, message_id, command_id=command_id)

    def retry_reply(self, session_id, message_id, *, command_id):
        from aros_research.spirit.replies import retry_reply
        return retry_reply(self, session_id, message_id, command_id=command_id)
