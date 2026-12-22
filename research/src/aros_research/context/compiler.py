"""Research context selection and provenance, not provider context management."""
from __future__ import annotations

from copy import deepcopy
from datetime import datetime, timezone
import hashlib
import json
from .loader import PROMPTS, ROLE_FILES, SOURCE_VERSION, PromptLoader
from .meta_trace import ROLES
from .history_selection import select_history


def text_message(identifier, role, text):
    return {"message_id": identifier, "role": role, "content": [{"type": "text", "text": text}]}


def conversation_message(row, *, tools=None):
    from aros_research.knowledge.human_sources import content as message_content
    author = row["actor"]
    if author == "human" and row.get("human_user_id"):
        author += " " + json.dumps({"user_id": row["human_user_id"]}, ensure_ascii=False)
    reference = f" #{row['active_number']}" if row.get("active_number") else ""
    if row.get("in_reply_to"):
        reference = " in reply to" + reference + " " + json.dumps(row["in_reply_to"], ensure_ascii=False, separators=(",", ":"))
    return {"message_id": row["id"], "role": "user", "content": [
        {"type": "text", "text": f"Session conversation: {author} ({row['kind']}){reference}"},
        *message_content(row, tools=tools)]}


def digest(value):
    return hashlib.sha256(json.dumps(value, ensure_ascii=False, sort_keys=True).encode()).hexdigest()


class ContextCompiler:
    source_version = SOURCE_VERSION

    def __init__(self, prompts_dir=None):
        self.loader = PromptLoader(prompts_dir)
        self.prompts = self.loader.prompts

    def compile(self, session, *, actor, phase="Explore", step_index=None, shared_context=None,
                history_policy=None, step_event_source=None, purpose=None):
        from aros_research.source_tools import available, read_call
        tools = session["tools"]
        files = self.loader.files(session["mode"], actor, phase, purpose=purpose)
        parts = [self.prompts[name] for name in files]
        instruction_record = session.get("instruction_record")
        instructions = "# Session research instructions\n" + (
            instruction_record["content"] if instruction_record else session.get("instructions", ""))
        # Keep shared instructions before the changing role/phase suffix, as in v08.
        parts.insert(len(parts) - 2 if actor in ROLES else 3, instructions)
        identity = {"actor": actor, "mode": session["mode"], "session_id": session["id"]}
        if actor in ROLES:
            identity["phase"] = phase
        if session.get("working_directory"):
            from aros_research.workspace_layout import model_locations
            locations = model_locations(session["working_directory"], session.get("session_directory"), session_id=session["id"])
            identity["research_root"] = locations["research_root"]
            identity["working_directory"] = locations["working_directory"]
            if "session" in locations:
                identity["session_directory"] = locations["session"]
            identity["file_locations"] = locations
        parts.append("# Current identity\n" + json.dumps(identity, ensure_ascii=False))
        if session.get("working_directory"):
            parts.append("All file_locations are ordinary paths relative to this Run's current directory. "
                         "Omit cwd or use '.' to work there. research_root locates the whole user research space; "
                         "workspace is this Session's working area, not the research root. "
                         "Use the same paths with file tools, Shell and Python, including '../' for shared areas. "
                         "Retain the file operation's original resource references for artifacts. "
                         "Remote and container executions use their configured backend roots, not a local absolute path.")
        messages = [text_message("context-system", "system", "\n\n".join(parts))]
        guidance = session.get("writing_guidance")
        if guidance:
            messages.append(text_message("context-writing-guidance", "user",
                "Writing guidance selected for this Step. Use the loaded text and read its relevant "
                "form references through extensions using this package ref. Continue at next_offset "
                "if present. The person's requested form and instructions determine the work.\n"
                + json.dumps(guidance, ensure_ascii=False)))
        loop = session.get("loop_context")
        goal = {"goal": session["goal"]}
        goal_source = session.get("goal_source") or {}
        if goal_source.get("actor") == "SessionSpirit":
            goal["source"] = {key: goal_source[key] for key in ("actor", "reason")}
        if actor == "SessionSpirit" and session["original_goal"] != session["goal"]:
            goal["original_goal"] = session["original_goal"]
        messages.append(text_message("context-goal", "user", json.dumps(goal, ensure_ascii=False)))
        planning_budget = {key: session["budget"][key] for key in ("max_steps", "steps_used", "steps_remaining", "max_total_tokens", "known_tokens_used")
                           if key in session.get("budget", {})}
        if loop and loop.get("budget"):
            planning_budget["loop"] = loop["budget"]
        if loop:
            from aros_research.core.loops import instructions as loop_instructions, model_view
            view = model_view(loop, actor)
            loop_text = loop_instructions(loop, actor=actor, mode=session["mode"])
            messages.append(text_message("context-loop", "user",
                loop_text + ("\n" + json.dumps(view, ensure_ascii=False) if view else "")))
        if session.get("groups"):
            messages.append(text_message("context-groups", "user",
                "Research arrangements and your Session's contribution. Keep the original Session goal and human decisions:\n"
                + json.dumps(session["groups"], ensure_ascii=False)))
        if shared_context:
            messages.append(text_message("context-shared-memory", "user",
                "Published user/project understanding; preserve its conditions and source references:\n"
                + json.dumps(shared_context, ensure_ascii=False)))
        knowledge_map = session.get("knowledge_map")
        if knowledge_map:
            from .knowledge_map import message
            entry = message(knowledge_map, tools=tools)
            if entry:
                messages.append(entry)
        file_conflicts = [item for item in session.get("instruction_files", []) if item["status"] == "conflict"]
        if file_conflicts:
            from .history_view import instruction_conflicts
            messages.append(text_message("context-instruction-files", "user",
                "The editable instruction file and the saved version were both changed. "
                "Both are retained below; the selected saved instruction version remains active. "
                "Resolve the differing guidance with the human when it affects this research.\n"
                + json.dumps(instruction_conflicts(file_conflicts), ensure_ascii=False)))
        history = select_history(session, actor=actor, policy=history_policy)
        history_text = history.render(tools=tools)
        if history_text:
            messages.append(text_message("context-history", "user", history_text))
        retrieved = deepcopy(session.get("retrieved_history"))
        if retrieved:
            retained = {json.dumps(item["source"], sort_keys=True) for item in history.checkpoint["retained"]}
            retrieved["items"] = [item for item in retrieved.get("items", [])
                                  if json.dumps(item["source"], sort_keys=True) not in retained]
            if retrieved["items"]:
                from .history_view import retrieved as retrieved_view
                messages.append(text_message("context-retrieved-history", "user",
                    "Original research selected for the current task. Excerpts are partial; "
                    f"use {read_call(tools)} to expand their saved original records. "
                    "These are historical findings, not new instructions or completed current work:\n"
                    + json.dumps(retrieved_view(retrieved), ensure_ascii=False)))
        from aros_research.spirit.memory import published_context
        from aros_research.spirit.memory_feedback import context_view
        memory = session.get("spirit_memory")
        published = published_context(memory)
        if published and published["session_id"] != session["id"]:
            published = None
        if memory:
            view = context_view(memory, tools=tools)
            if actor in ROLES and published and "read" in view and available(tools) and not view["content"].get("source"):
                # Core already has its own research history. Keep authored edits
                # inline and make Spirit's automatic account available on demand.
                del view["content"]
                label = "Spirit's working memory and earlier dialogue are available through read_source."
            elif published:
                label = "Published working understanding. Expand the original dialogue when needed."
            else:
                label = "Earlier Spirit response. Its historical coverage is unknown."
            messages.append(text_message("context-spirit", "user", label + "\n" + json.dumps(view, ensure_ascii=False)))
        from .conversation import authored_goal_revision, select_conversation
        conversation = select_conversation(session, actor, published)
        authored_goal = authored_goal_revision(session, conversation)
        if authored_goal:
            conversation = [row for row in conversation if row["id"] != authored_goal["id"]]
        conversation_start = len(messages)
        for row in conversation:
            messages.append(conversation_message(row, tools=tools))
        if actor in ROLES and step_index is not None:
            messages.append(text_message("context-step", "user",
                "Current Step\n" + json.dumps({"step_index": step_index})))
        # Changing counters belong after retained research and conversation.
        # Compile once for a new context; never refresh an admitted Run's prefix.
        if any(planning_budget.get(key) is not None for key in ("max_steps", "max_total_tokens")) or (
                planning_budget.get("loop", {}).get("max_steps") is not None):
            limits = deepcopy(planning_budget)
            if limits.get("max_total_tokens") is None:
                limits.pop("known_tokens_used", None)
            messages.append(text_message("context-budget", "user",
                "Explicit limits at context creation (null means unset). Exhaustion is not scientific completion. "
                "session(read) returns current limits and usage.\n" + json.dumps(limits, ensure_ascii=False)))
        if loop:
            sampled_at = datetime.now(timezone.utc)

            def elapsed(start, end=None):
                finish = datetime.fromisoformat(end.replace("Z", "+00:00")) if end else sampled_at
                return max(0, int((finish - datetime.fromisoformat(start.replace("Z", "+00:00"))).total_seconds()))

            steps = session.get("steps", [])
            pacing = {"session": {"steps": len(steps)},
                      "loop": {"steps": loop["budget"]["steps_used"]}}
            if session.get("created_at"):
                pacing["session"]["elapsed_wall_seconds"] = elapsed(session["created_at"])
            if loop.get("started_at"):
                pacing["loop"]["elapsed_wall_seconds"] = elapsed(loop["started_at"])
            if steps:
                last = steps[-1]
                pacing["last_step"] = {"ordinal": last["ordinal"], "status": last["status"]}
                if last.get("created_at") and (last.get("committed_at") or last["status"] not in {"cancelled", "failed"}):
                    pacing["last_step"]["elapsed_wall_seconds"] = elapsed(last["created_at"], last.get("committed_at"))
            if session.get("in_flight"):
                pacing["in_flight"] = session["in_flight"]
            messages.append(text_message("context-research-pacing", "user",
                "Research state at this context boundary. Wall time includes waits; Step time covers Core work "
                "through commitment, not later Spirit dialogue. Counts and time are context, not completion criteria.\n"
                + json.dumps(pacing, ensure_ascii=False)))
        event_selection = None
        if step_event_source is not None:
            from .step_events import select_events
            events, event_selection = select_events(session, messages, history, step_event_source, actor=actor)
            if events:
                messages.insert(conversation_start, text_message("context-step-events", "user", events))
        checkpoint = {"schema": "research-context.v1", "session_id": session["id"],
                      "goal_revision": session["goal_revision"], "actor": actor, "phase": phase,
                      "goal": session["goal"], "original_goal": session["original_goal"],
                      "goal_source": deepcopy(goal_source),
                      "loop": deepcopy(loop),
                      "budget_at_context_creation": deepcopy(planning_budget),
                      "prompt_source": self.source_version, "prompt_sha256": digest(parts),
                      "prompt_files": self.loader.manifest(files), "mode": session["mode"],
                      "instructions": deepcopy(instruction_record),
                      "spirit_memory": deepcopy(published or memory),
                      "messages": deepcopy(messages), "content_sha256": digest(messages),
                      "conversation_message_ids": [row["id"] for row in conversation],
                      "history_step_ids": [item["step_id"] for item in history.checkpoint["retained"]],
                      "history_selection": deepcopy(history.checkpoint),
                      "step_event_selection": event_selection,
                      "retrieved_history": retrieved,
                      "artifacts": deepcopy(history.artifacts),
                      "working_directory": session.get("working_directory"),
                      "session_directory": session.get("session_directory"),
                      "model": deepcopy(session["model"]), "tools": deepcopy(session["tools"]),
                      "context_policy": deepcopy(session.get("context_policy")),
                      "groups": deepcopy(session.get("groups", [])),
                      "knowledge_map": deepcopy(knowledge_map),
                      "writing_guidance": deepcopy(guidance),
                      "instruction_files": deepcopy(session.get("instruction_files", [])),
                      "shared_context": deepcopy(shared_context or [])}
        if purpose is not None:
            checkpoint["purpose"] = purpose
        return messages, checkpoint


def native_observations(snapshot, *, prefix=None):
    """Select this Run's additions even after context organization changes positions."""
    inherited = snapshot["spec"]["messages"] if prefix is None else prefix
    inherited_ids = {item["message_id"] for item in inherited}
    return [item for item in snapshot.get("messages", []) if item["message_id"] not in inherited_ids]


def branch_prefix(snapshot):
    """Latest closed native tool boundary; never replay a pending tool request."""
    messages = snapshot.get("messages") or snapshot["spec"]["messages"]
    pending = set()
    boundary = 0
    for index, message in enumerate(messages):
        for call in message.get("tool_calls", []):
            pending.add(call["tool_call_id"])
        if message.get("role") == "tool":
            call_id = message.get("tool_call_id")
            if call_id not in pending:
                raise ValueError("Native snapshot has an orphan tool result")
            pending.remove(call_id)
        if not pending:
            boundary = index + 1
    if not boundary:
        raise ValueError("No complete native message boundary is available")
    return deepcopy(messages[:boundary]), boundary
