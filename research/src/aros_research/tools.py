"""Research tool implementations over domain services and the common Harness."""
from __future__ import annotations

from copy import deepcopy

import json
from pathlib import Path

from .external_tools import ExternalTools
from .knowledge.citation_tools import ACTIONS as CITATION_ACTIONS, PROPERTIES as CITATION_PROPERTIES
from .knowledge.reference_tools import PROPERTIES as REFERENCE_PROPERTIES
from .knowledge.coverage_access import ACTIONS as COVERAGE_ACTIONS
from .knowledge.inquiries import PROPERTIES as INQUIRY_PROPERTIES
from .knowledge.model_view import PAGE_SIZE as KNOWLEDGE_PAGE_SIZE, result_view as knowledge_result_view
from .knowledge.library_tools import ACTIONS as LIBRARY_ACTIONS, PROPERTIES as LIBRARY_PROPERTIES
from .knowledge.collection_tools import ACTIONS as COLLECTION_ACTIONS, PROPERTIES as COLLECTION_PROPERTIES
from .knowledge.overview_access import PROPERTIES as OVERVIEW_PROPERTIES
from .knowledge.synthesis_access import PROPERTIES as SYNTHESIS_PROPERTIES
from .knowledge.operations import project_tool as project_knowledge_tool
from .knowledge.task_tools import ACTIONS as KNOWLEDGE_TASK_ACTIONS
from .ttcs.results import RUN_READ_PROPERTIES


TTCS_CONTENT = {
    "type": "array", "items": {"type": "object", "anyOf": [{"required": ["type"]}, {"required": ["text"]}], "properties": {
        "type": {"type": "string", "enum": ["text", "image", "audio", "file", "native"]},
        "text": {"type": "string"}, "source": {"type": "object"},
        "provider": {"type": "string"}, "data": {},
    }},
    "description": 'Native content blocks: text uses {"type":"text","text":"..."}; image/audio/file use source asset references; native uses provider and data.',
}


TTCS_TOOL = {
    "name": "ttcs",
    "description": "Delegate specific questions to Generator, Verifier or Reviewer branches. Use distinct goals, depends_on for work that needs earlier results, or replicas for independent alternatives. Tell branches which findings would change your next action and need an early report. Only a separate branch report confirms early feedback. Large context_files are split for research and synthesis. Submit returns a task reference. Continue independent work while results arrive. Status shows progress, blockers and known usage. Wait for the contributions and assets. A branch finding or repeated tool observation can return early with terminal=false. The work continues. Act on the update or wait again. To inspect a trace_ref, read with task_id, run_id, revision and event_cursor. Select snapshot (messages and result), observations (tools and usage) or spec, and follow next_offset.",
    "input_schema": {
        "type": "object", "properties": {
            "action": {"type": "string", "enum": ["submit", "continue", "status", "wait", "input", "pause", "resume", "cancel", "read"]},
            "goal": {"type": "string", "minLength": 1,
                     "description": "Required for submit: the shared goal of the delegated task, including when branches have individual goals."},
            "task_id": {"type": "string"},
            "roles": {"type": "array", "items": {"type": "string", "enum": ["Generator", "Verifier", "Reviewer"]}},
            "branches": {"type": "array", "items": {"type": "object", "properties": {
                "branch_id": {"type": "string"}, "role": {"type": "string", "enum": ["Generator", "Verifier", "Reviewer"]},
                "goal": {"type": "string"}, "depends_on": {"type": "array", "items": {"type": "string"}}},
                "required": ["branch_id", "role"], "additionalProperties": False},
                "description": "Distinct contributions toward the top-level goal, with optional dependencies. For continue, add new branch IDs referencing retained earlier contributions."},
            "branch_id": {"type": "string", "description": "Omit to address the whole task. Input follows the selected branch and its unfinished dependents, including integration. Controls select one branch."},
            "replicas": {"type": "integer", "minimum": 1},
            "text": {"type": "string", "description": "For continue: the follow-up question or correction. Without branches, continue with the task's retained role profile. context, context_files and materials append versioned evidence to the new contributions without rewriting prior Runs."},
            "context": {**TTCS_CONTENT, "description": "Inline content blocks. Put file paths in context_files."},
            "source_id": {"type": "string", "description": "For read: use the frozen source_id from a supplied reference, materials.sources in status or result.materials.sources in wait."},
            **RUN_READ_PROPERTIES,
            "block": {"type": "integer", "minimum": 0},
            "offset": {"type": "integer", "minimum": 0},
            "limit": {"type": "integer", "minimum": 1, "maximum": 65536},
            "original": {"type": "boolean", "description": "For read: return captured file bytes as base64 instead of a native parsed block. Offsets are bytes for original files, characters for parsed text."},
            "context_files": {"type": "array", "items": {"type": "string"},
                              "description": "Source files relative to the current working directory, including ../ paths to shared research areas. Reading and preparation run in the background."},
            "materials": {"type": "array", "items": {"type": "object", "properties": {
                "ref": {"type": "object"}, "content": TTCS_CONTENT},
                "required": ["ref", "content"], "additionalProperties": False},
                "description": "Supply acquired sources as exact references and native content. To share a retained TTCS result, include its ttcs_run or ttcs_material reference in ref. A reference in prose alone does not grant access."},
        }, "required": ["action"],
    },
}

KNOWLEDGE_TOOL = {
    "name": "knowledge",
    "description": "",
    "input_schema": {
        "type": "object", "properties": {
            "action": {"type": "string", "enum": ["providers", "find", "read", "entries", "ingest", "save", "reference", "history", "related", "investigate", "interpret", "acquire", "query", "search", "overview", "synthesize", "map", *sorted(KNOWLEDGE_TASK_ACTIONS), *sorted(LIBRARY_ACTIONS), *sorted(COLLECTION_ACTIONS), *sorted(CITATION_ACTIONS)]},
            **OVERVIEW_PROPERTIES,
            **SYNTHESIS_PROPERTIES,
            **INQUIRY_PROPERTIES,
            **LIBRARY_PROPERTIES,
            **COLLECTION_PROPERTIES,
            **CITATION_PROPERTIES,
            **REFERENCE_PROPERTIES,
            "task_id": {"type": "string"},
            "operation_id": {"type": "string", "minLength": 1,
                "description": "Read an accepted search or acquisition without submitting it again. For search, omit query/queries/providers and page with offset/limit. For acquire, omit sources and page with after/limit."},
            "after": {"type": "integer", "minimum": -1,
                "description": "For acquire with operation_id: ordinal before the requested page, initially -1. next_after advances pages; reuse the same after to refresh entries that were pending."},
            "text": {"type": "string", "description": "For save/cite: complete Markdown note/topic, including unsaved editor text; never a paginated excerpt. For annotate: the source comment. Otherwise input or follow-up for an existing task."},
            "message": {"type": "object", "description": "Native user content instead of text for task input or continue."},
            "source_run_id": {"type": "string", "description": "For continue/result: the exact completed Run returned by status/wait or catalog.read."},
            "section": {"type": "string", "enum": ["materials", "syntheses", "documents", "references", "organization"],
                        "description": "For result: the saved contribution directory to page with offset/limit (default 20, maximum 100)."},
            "providers": {"type": "array", "items": {"type": "string"}},
            "sources": {"type": "array", "items": {"oneOf": [{"type": "string"}, {"type": "object"}]},
                        "description": "Required for a new acquire: URLs, paths or retained source references. Read an accepted acquisition using operation_id instead. For save: exact Knowledge references (origin, object_id, version_id). For partial parsing, pass parsing.next_source unchanged to continue. Older responses use material.ref and parsing.next_parse_cursor with the same parsing options."},
            "query": {"type": "string"},
            "queries": {"type": "array", "minItems": 1,
                "items": {"type": "string", "minLength": 1, "maxLength": 4096},
                "description": "For search: independent queries searched concurrently and merged by rank with source attribution. Supply query or queries, not both. Distinct queries share one operation_id; search with that ID reads saved results."},
            "mode": {"type": "string", "enum": ["auto", "keyword", "semantic"], "description": "For query: auto combines available keyword, semantic and relation retrieval. Semantic requires the user's configured embedding index."},
            "include_history": {"type": "boolean", "description": "For query: also consider retained historical source interpretations; results keep exact versions."},
            "path": {"type": "string", "description": "Required for ingest: an existing local file. For save: optional Markdown path starting with Knowledge/notes/ (note) or Universe/topics/ (topic), relative to the user research root regardless of the current directory; revisions retain the existing file. Current-directory paths and workspace:/// paths are also accepted. For other file operations: relative to the current working directory, including ../ to shared research areas. For entries: directory within the frozen collection (empty for its root)."},
            "question": {"type": "string", "description": "For investigate: the knowledge question or organization goal, its scope and desired result. Supply relevant sources/materials/context when available; the Knowledge Agent chooses and carries out the retrieval, reading and integration steps."},
            "title": {"type": "string", "description": "Required for save and collection save, including revisions. Retain the existing title unless renaming."},
            "context": {"type": "array", "items": {"type": "object"},
                        "description": "For investigate: relevant native content blocks, source excerpts, observations or images to accompany the question. The child also receives the current research goals and Step identity."},
            "background": {"type": "boolean", "description": "For investigate or interpret: return a persistent task immediately and deliver its result to this Agent Loop when ready. For acquire: accept all sources and immediately return operation_id and a material page; use acquire with that operation_id to read completed sources while the rest continue."},
            "kind": {"type": "string", "description": "For save: note or topic."}, "object_id": {"type": "string"},
            "base_ref": {**OVERVIEW_PROPERTIES["material_ref"], "description": "For save/annotate/reference: the exact document, comment or bibliography entry version you edited. Omit to create; unchanged provenance is retained."},
            "expected_file_text": {"type": ["string", "null"], "description": "For save after an external file conflict: the exact existing file contents you read (null if missing). The new document goes in text. Omit this precondition for ordinary saves."},
            "profile": {"type": "object", "properties": {
                "aliases": {"type": "array", "items": {"type": "string"}},
                "summary": {"type": "string"},
                "properties": {"type": "array", "items": {"type": "object", "properties": {
                    "name": {"type": "string", "minLength": 1},
                    "value": {"oneOf": [{"type": ["null", "boolean", "number", "string"]}, OVERVIEW_PROPERTIES["material_ref"]]},
                    "unit": {"type": "string"}, "conditions": {"type": "object"},
                    "sources": {"type": "array", "items": OVERVIEW_PROPERTIES["material_ref"]}},
                    "required": ["name", "value"], "additionalProperties": False}},
                }, "additionalProperties": False,
                "description": "For save: versioned aliases, summary and typed properties; values are JSON primitives or exact Knowledge references. Omit to retain the profile; {} clears it. Reference properties retain conditions and sources in the existing graph."},
            "relations": {"type": "array", "items": {"type": "object", "properties": {
                "predicate": {"type": "string"}, "target": OVERVIEW_PROPERTIES["material_ref"],
                "conditions": {"type": "object"}, "sources": {"type": "array", "items": OVERVIEW_PROPERTIES["material_ref"]}},
                "required": ["predicate", "target"], "additionalProperties": False},
                "description": "For save: relationships to exact knowledge versions; omit when retaining existing relationships. To bind a Markdown/wiki link explicitly, use references/embeds and conditions.vault_link={source: its destination without #anchor, anchor: its heading or empty string}. The selected target version remains fixed."},
            "category": {"type": "string", "enum": ["all", "papers", "books", "documents", "data", "code", "web", "media", "notes", "topics", "references", "materials"],
                         "description": "For find/query: retained originals, notes, topics or bibliographic references. Parsed passages keep their original material category; all excludes processing records."},
            "base_version": {"type": "string", "description": "For ingest: the existing object's current version when publishing an update."},
            "metadata": {"type": "object"},
            "text_representation": {"type": "string", "description": "For ingest: an optional reusable reading or explanation. Published separately with a reference to the complete original, never replacing it."},
            "ref": {"type": "object", "anyOf": [OVERVIEW_PROPERTIES["material_ref"],
                {"type": "object", "properties": {"kind": {"type": "string", "enum": [
                    "native_observation", "session_spirit_memory", "long_memory_raw"]}},
                 "required": ["kind"], "additionalProperties": True}],
                "description": "Required for read, entries, related, organize and annotations; optional for library. For read, set ref=material_ref for the original "
                    "or ref=representation_ref for parsed text; the material_ref/representation_ref pair belongs to overview. "
                    "Copy the complete returned ref object unchanged, not a title, path, single ID or {ref: ...} wrapper. "
                    "Universe refs require origin, object_id and version_id. A continuation can read its local "
                    "native_observation source_index reference unchanged. For native_observation, session_spirit_memory "
                    "or long_memory_raw, preserve kind and every owner-provided source/version field instead of converting to a Universe ref."},
            "cursor": {"type": "string"},
            "pointer": {"type": "string", "description": "For read of a JSON Universe object: select an exact field using JSON Pointer, e.g. /step/meta_trace. offset and limit then page the selected field's UTF-8 bytes. Omit for the original file."},
            "original": {"type": "boolean", "description": "For native_observation read: return the saved Image selected by ref.content_index as a native image. Default reads return concise source references. The saved preview is not recomputed from the current workspace file; offset and limit apply only to text reads."},
            "direction": {"type": "string", "enum": ["out", "in", "both"],
                          "description": "For related: out follows this object's relations; in finds objects derived from or referring to this exact version."},
            "predicate": {"type": "string", "description": "For related: select this relationship type."},
            "through": {"type": "integer", "minimum": 0,
                        "description": "For related: use source_cut from a prior query to keep the same source versions."},
            "target_history": {"type": "boolean", "description": "For related in/both: also find references to earlier versions of this object."},
            "offset": {"type": "integer", "minimum": 0},
            "limit": {"type": "integer", "minimum": 1,
                "description": "For a new search: results per query and provider, default 5, maximum 10. Search initially shows 20 merged results; follow next_offset with operation_id. For search with operation_id: page size, default 20, maximum 100. For read: page size, default 8192, at most 32768; follow next_offset for more. Original files use bytes, native text readers use characters. For background acquire or acquire with operation_id: material count, default 20, maximum 200."},
        }, "required": ["action"],
    },
}
KNOWLEDGE_TOOL = project_knowledge_tool(KNOWLEDGE_TOOL)


def tool_result(call, value, *, error=False):
    return {"tool_call_id": call["tool_call_id"], "is_error": error,
            "content": [{"type": "text", "text": json.dumps(value, ensure_ascii=False)}]}


class ResearchTools:
    def __init__(self, data_dir, gateway, research, *, universe_executable=None, storage=None, on_run_observed=None):
        from .database import StorageConfig
        self.data_dir = Path(data_dir)
        self.storage = storage or StorageConfig.from_environment()
        self.gateway = gateway
        self.research = research
        self.universe_executable = universe_executable
        self.on_run_observed = on_run_observed

    def handlers(self):
        handlers = {"ttcs": self.ttcs, "extensions": self.extensions}
        if self.universe_executable:
            handlers["knowledge"] = self.knowledge
            handlers["read_source"] = self.read_source
        return handlers

    def read_source(self, run, call):
        from .source_tools import handle
        return handle(self, run, call)

    def extensions(self, run, call):
        from .tool_scope import check
        check(run["spec"], "extensions", call["arguments"])
        from .extension_actions import handle_extension_call
        return handle_extension_call(run, call, self.gateway)

    def _observe(self, snapshot, actor):
        if snapshot["spec"]["domain"].get("session_id"):
            self.research.observe_related_run(snapshot, actor=actor)

    def _register(self, spec, actor):
        if spec["domain"].get("session_id"):
            from .core.dispatch import register_related_run
            register_related_run(self.research, spec, actor)

    def _tool_observations(self, snapshot, actor):
        from .support_tool_errors import tool_failures
        return tool_failures(self.data_dir, self.storage, snapshot, actor)

    def _advance_child_tools(self, snapshot, actor):
        return ExternalTools(self.gateway, self.handlers(),
            state_path=self.storage.target(self.data_dir / "research.sqlite")).advance(snapshot,
            observations=self._tool_observations(snapshot, actor))

    def _assignment(self, kind, task_id, spec, call, *, mode="background"):
        domain = spec["domain"]
        if domain.get("session_id"):
            from .loop_work import check
            check(self.research, domain["session_id"])
            from .support_results import register
            register(self.research, kind, task_id, session_id=domain["session_id"],
                     loop_id=domain.get("loop_id"), origin_run_id=spec["run_id"],
                     tool_call_id=call["tool_call_id"], delivery_mode=mode)

    @staticmethod
    def _child_tools(spec, *, scaling=False):
        tools = [tool for tool in spec.get("tools", [])
                 if tool["name"] not in {"active", "ask", "session", "ttcs"}]
        from .tool_scope import catalog, restricted
        if restricted(spec):
            from .knowledge.delegation import backend_tools
            tools = backend_tools(tools)
        tools = catalog(spec, tools)
        if any(tool["name"] == "ttcs" for tool in spec.get("tools", [])):
            from .ttcs.results import reader_tool
            tools.append(reader_tool(TTCS_TOOL, report=scaling))
        return tools

    def _branches(self, spec, requests, native):
        from .ttcs import BranchSpec
        external = [tool["name"] for tool in native if tool["name"] in spec.get("external_tools", [])]
        branches = []
        for request in requests:
            model, fallbacks = self._model(spec, "TTCS/" + request["role"])
            branches.append(BranchSpec(request["branch_id"], request["role"], model, native,
                budget=spec.get("budget", {}), external_tools=external, fallback_models=fallbacks,
                budget_group_id=spec.get("budget_group_id"), goal=request.get("goal"),
                depends_on=request.get("depends_on", ())))
        return branches

    def _model(self, spec, actor):
        session_id = spec["domain"].get("session_id")
        if session_id:
            from .core.models import resolve
            return resolve(self.research, session_id, actor)
        return spec["model"], spec.get("fallback_models", [])

    def _ttcs_model_update(self, task_id, actor):
        from .core.models import delegated_selection
        return delegated_selection(self.research, "ttcs", task_id, actor)

    def _knowledge_profile(self, spec):
        from .knowledge.delegation import worker_tools
        defaults = self.research.tool_catalog() if self.research.tool_catalog else spec.get("tools", [])
        tools = self._child_tools({**spec, "tools": spec.get("tools") or defaults})
        tools = worker_tools(tools)
        return {"tools": tools, "external_tools": [tool["name"] for tool in tools
                if tool["name"] in {"knowledge", "read_source", "extensions", "ttcs"}]}

    def ttcs(self, run, call):
        from .tool_scope import check
        check(run["spec"], "ttcs", call["arguments"])
        from .loop_work import coordinate
        from .support_parent import admit_run
        domain = run["spec"]["domain"]
        if call["arguments"]["action"] in {"submit", "continue"} and domain.get("session_id"):
            with coordinate(self.research, domain["session_id"]):
                admit_run(self.research, run["spec"])
                return self._ttcs(run, call)
        return self._ttcs(run, call)

    def _ttcs(self, run, call):
        from .ttcs import BranchSpec, TTCSService
        from .ttcs.results import collection_ready, has_run_reader, material_view, status_view
        from .support_results import model_result, publish_ttcs
        service = TTCSService(self.storage.target(self.data_dir / "ttcs.sqlite", "ttcs"), self.gateway,
                              on_run_prepared=self._register, on_run_observed=self.on_run_observed,
                              model_update=self._ttcs_model_update)
        args, spec = call["arguments"], run["spec"]
        readable = has_run_reader(spec)
        key = f"{spec['run_id']}:{call['tool_call_id']}"
        action = args["action"]
        polling = action in {"status", "wait"}
        collection = None

        def reply(task, blocked=()):
            if readable and action in {"status", "wait", "continue"} and "receipt_id" not in task:
                value = status_view(task)
            else:
                value = model_result("ttcs", task, spec=spec, service=self.research) if readable else task
            materials = task.get("result", task).get("materials")
            if readable and materials and (materials["sources"] or materials["state"] != "ready"):
                value.get("result", value)["materials"] = material_view(materials)
            return tool_result(call, {**value, "blocked": blocked} if blocked else value)

        if action == "submit":
            try:
                saved = service.get(key)
            except KeyError:
                pass
            else:
                self._assignment("ttcs", key, spec, call)
                if collection_ready(saved):
                    publish_ttcs(self.research, service.collect(key, "research-support"))
                return reply(saved)
            goal = args.get("goal")
            if not isinstance(goal, str) or not goal.strip():
                raise ValueError("ttcs submit requires a nonempty top-level goal for the shared task; "
                                 "keep individual contribution goals in branches[].goal.")
            from .workspace_layout import support_directory
            session_id = spec["domain"].get("session_id")
            if not session_id:
                raise ValueError("Scaling needs its owning research Session")
            session = self.research.store.require("research_sessions", session_id)
            directory = support_directory(session_id, "scaling", session_root=session["session_directory"])
            write_scope = {"roots": [directory]}
            native = self._child_tools({**spec, "write_scope": write_scope}, scaling=True)
            external = [tool["name"] for tool in native if tool["name"] in spec.get("external_tools", [])]
            from .ttcs.branches import submission_branches
            branches = self._branches(spec, submission_branches(service.path, spec, args), native)
            integrator = None
            if args.get("integrate", False):
                model, fallbacks = self._model(spec, "TTCS/Integrator")
                integrator = BranchSpec("integration", "Integrator", model, native,
                    budget=spec.get("budget", {}), external_tools=external, fallback_models=fallbacks,
                    budget_group_id=spec.get("budget_group_id"))
            task = service.submit(key, goal=goal, scope=spec["scope"],
                                  workspace_root=spec["workspace_root"], branches=branches,
                                  working_directory=spec.get("working_directory", "."),
                                  context=args.get("context", []),
                                  context_files=args.get("context_files", []),
                                  materials=args.get("materials", []),
                                  integrator=integrator,
                                  scaling_directory=directory, write_scope=write_scope,
                                  execution_target=deepcopy(spec.get("execution_target")),
                                  parent={name: spec["domain"][name] for name in ("session_id", "loop_id", "step_id")
                                          if spec["domain"].get(name)})
            self._assignment("ttcs", key, spec, call)
        else:
            if action == "report":
                from .ttcs.results import report_origin
                task_id, branch_id = report_origin(service.path, spec)
            else:
                task_id = args.get("task_id")
                if not isinstance(task_id, str) or not task_id.strip():
                    raise ValueError(f"ttcs {action} requires a task_id from the original delegation")
            task = service.identity(task_id)
            from .core.run_identity import registered_scope
            session_id = spec["domain"].get("session_id")
            if (task["parent"].get("session_id") != session_id
                    or any(task["scope"].get(key) != spec["scope"].get(key) for key in ("user_id", "workspace_id"))
                    or (task["scope"] != spec["scope"] and (
                    not session_id or not registered_scope(self.research, session_id, task["scope"])))):
                raise ValueError("This task belongs to another research scope")
            if action == "report":
                from .support_results import report_ttcs
                if args.get("task_id", task_id) != task_id:
                    raise ValueError("A branch can report only on its own task")
                if args.keys() - {"action", "text", "task_id"} or not isinstance(args.get("text"), str) or not args["text"].strip():
                    raise ValueError("Report requires text and goes directly to Main")
                saved = report_ttcs(self.research, task_id, branch_id, spec["run_id"], call["tool_call_id"], args["text"])
                return tool_result(call, {"task_id": task_id, "branch_id": branch_id, "result_id": saved["id"]})
            if action == "read":
                from .ttcs.read_scope import check_branch_read
                selected = [args[name] for name in ("run_id", "source_id") if args.get(name) is not None]
                if len(selected) != 1 or not isinstance(selected[0], str) or not selected[0].strip():
                    raise ValueError("ttcs read requires exactly one nonempty run_id or source_id")
                check_branch_read(service.path, spec, args)
                if args.get("run_id"):
                    value = service.read_run(task_id, args["run_id"], record=args.get("record", "snapshot"),
                        revision=args.get("revision"), event_cursor=args.get("event_cursor"), pointer=args.get("pointer"),
                        offset=args.get("offset", 0), limit=args.get("limit", 16384))
                else:
                    value = service.source(task_id, args["source_id"], block=args.get("block", 0),
                                       offset=args.get("offset", 0), limit=args.get("limit", 65536),
                                       original=args.get("original", False), model_view=True)
                content = value.pop("content", [])
                result = tool_result(call, value)
                result["content"].extend(content)
                return result
            if action == "input":
                message = {"message_id": key, "role": "user", "content": [{"type": "text", "text": args["text"]}]}
                task = service.input(task_id, message, key, branch_id=args.get("branch_id"))
                task["input_delivery"] = service.runs.input_delivery("ttcs:" + task_id, key)
            elif action in {"pause", "resume", "cancel"}:
                task = service.control(task_id, action, key, branch_id=args.get("branch_id"))
            elif action == "continue":
                from .support_parent import admit_run
                from .preparatory_work import includes
                admit_run(self.research, spec)
                if not includes(self.research, session_id, spec["domain"].get("loop_id"), task["parent"].get("loop_id")):
                    raise ValueError("Continue the task in its owning Agent Loop")
                evidence = {name: args[name] for name in ("context", "context_files", "materials") if name in args}
                if args.get("branches"):
                    native = self._child_tools({**spec, "write_scope": {"roots": []}}, scaling=True)
                    task = service.extend(task_id, branches=self._branches(spec, args["branches"], native),
                                          command_id=key, feedback=args.get("text", ""), **evidence)
                else:
                    task = service.continue_task(task_id, command_id=key, text=args.get("text", ""), **evidence)
            elif polling:
                task, collection = service.poll(task_id, "research-support")
            else:
                raise ValueError("Unknown TTCS action")
        blocked = []
        for branch in task["runs"]:
            if not branch.get("run_id") or branch["status"] == "pending":
                continue
            if self.on_run_observed is not None and branch["status"] in {"completed", "failed", "cancelled"}:
                continue
            child = self.gateway.get(branch["run_id"])
            self._observe(child, "TTCS/" + branch["role"])
            failures = self._tool_observations(child, "TTCS/" + branch["role"])
            ExternalTools(self.gateway, self.handlers(),
                state_path=self.storage.target(self.data_dir / "research.sqlite")).advance(child, observations=failures)
            from .support_results import model_blocker
            blocker = model_blocker(child)
            if blocker is not None:
                blocked.append(blocker)
            else:
                tool_errors = (failures.blockers(child, self.gateway.pending_tools(branch["run_id"]))
                    if failures and child.get("waiting_reason") == "external_tools" and failures.held_calls() else [])
                if tool_errors:
                    blocked.extend(tool_errors)
                    continue
                from .knowledge.dependencies import pending_dependencies
                nested_calls = pending_dependencies(self.gateway, child)
                if not nested_calls:
                    continue
                from .knowledge import KnowledgeService, UniverseClient
                from .knowledge.dependencies import model_blockers
                universe = UniverseClient(self.data_dir / "universe", executable=self.universe_executable,
                                          scope=child["spec"]["scope"], storage=self.storage)
                knowledge = KnowledgeService(universe,
                    state_path=self.storage.target(self.data_dir / "knowledge.sqlite", "knowledge"), gateway=self.gateway)
                try:
                    blocked.extend(model_blockers(knowledge, child, research=self.research, calls=nested_calls))
                finally:
                    knowledge.close()
        if not polling and collection_ready(task):
            collection = service.collect(task["task_id"], "research-support")
        if collection is not None:
            publish_ttcs(self.research, collection)
            if action == "wait":
                return reply(collection, blocked)
        elif action == "wait" and not blocked:
            from .support_results import wait_notice
            notice = wait_notice(self.research, spec, "ttcs", task_id)
            return tool_result(call, notice) if notice else None
        return reply(task, blocked)

    def knowledge(self, run, call):
        from .knowledge.request_tool import request_fields, delegated_call, contribution
        for tool in run["spec"].get("tools", []):
            if fields := request_fields(tool):
                return contribution(self._knowledge_call(run, delegated_call(call, fields)), run["spec"])
        return self._knowledge_call(run, call)

    def _knowledge_call(self, run, call):
        from .tool_scope import check
        check(run["spec"], "knowledge", call["arguments"], research=self.research)
        domain = run["spec"]["domain"]
        action = call["arguments"]["action"]
        if action in {"investigate", "interpret", "continue", "overview", "synthesize"} and domain.get("session_id"):
            from .loop_work import coordinate
            from .support_parent import admit_run
            with coordinate(self.research, domain["session_id"]):
                if action in {"investigate", "interpret", "continue"}:
                    admit_run(self.research, run["spec"])
                return self._knowledge(run, call)
        from .knowledge.documents import DocumentConflict
        try:
            return self._knowledge(run, call)
        except DocumentConflict as error:
            from .workspace_layout import model_location
            current = error.details["document_conflict"]["current"]
            properties = next((tool.get("input_schema", {}).get("properties", {})
                for tool in run["spec"].get("tools", []) if tool.get("name") == "knowledge"), {})
            field = "working_text" if "working_text" in properties else "expected_file_text"
            return tool_result(call, {"code": "conflict", "message": str(error),
                "current_ref": current["object"]["ref"],
                "path": model_location(current["path"], run["spec"].get("working_directory", ".")),
                "next": "Read the current version and working file, then save the merged document in text, "
                    f"current_ref as base_ref and the observed file contents as {field}."}, error=True)

    def _knowledge(self, run, call):
        from .knowledge import KnowledgeService, UniverseClient, UniverseError
        args, spec = call["arguments"], run["spec"]
        action = args["action"]
        native_content = []
        page_limit = args.get("limit", KNOWLEDGE_PAGE_SIZE)
        if type(page_limit) is not int or page_limit < 1:
            raise ValueError("limit must be a positive integer")
        page_limit = min(page_limit, KNOWLEDGE_PAGE_SIZE)
        if action in {"read", "entries", "related"} and not isinstance(args.get("ref"), dict):
            raise ValueError(f"knowledge {action} requires a ref object selecting one exact source. "
                "For read, use ref=material_ref for the original or ref=representation_ref for parsed text. "
                "The material_ref/representation_ref pair belongs to overview and does not select a source for this action.")
        key = f"{spec['run_id']}:{call['tool_call_id']}"
        universe = UniverseClient(self.data_dir / "universe", executable=self.universe_executable,
                                  scope=spec["scope"], storage=self.storage)
        if action == "providers":
            from .knowledge.configuration import search_configuration
            value = {"items": [provider.description() for provider in search_configuration(self.data_dir)]}
        elif action == "read":
            limit = min(args.get("limit", 8192), 32768)
            if args.get("pointer") is not None and args["ref"].get("kind"):
                raise ValueError("pointer selects fields of a JSON Universe object; native source readers use their own references")
            if args["ref"].get("kind") == "native_observation":
                from .context.native_source import read_source
                value = read_source(self.research, args["ref"], caller=spec,
                                    offset=args.get("offset", 0), limit=limit, original=args.get("original", False))
                native_content = value.pop("content", [])
            elif args["ref"].get("kind") == "session_spirit_memory":
                from .spirit.memory import SpiritMemory
                session_id = args["ref"].get("session_id")
                if session_id != spec["domain"].get("session_id"):
                    raise KeyError(args["ref"].get("job_id"))
                from .core.run_identity import registered
                session = self.research.store.require("research_sessions", session_id)
                if json.loads(session["scope"]) != spec["scope"] and not registered(self.research, session_id, spec):
                    raise KeyError(args["ref"].get("job_id"))
                value = SpiritMemory(self.research).read(args["ref"], offset=args.get("offset", 0), limit=limit)
            elif args["ref"].get("kind") == "long_memory_raw":
                from .long_memory_access import read_source
                value = read_source(self.data_dir, self.gateway, args["ref"], scope=spec["scope"],
                                    offset=args.get("offset", 0), limit=limit, storage=self.storage,
                                    research=self.research, caller=spec)
            else:
                service = KnowledgeService(universe, state_path=self.storage.target(self.data_dir / "knowledge.sqlite", "knowledge"),
                                           gateway=self.gateway)
                try:
                    from .knowledge.session_sources import read_source
                    value = read_source(service, self.research, args["ref"], scope=spec["scope"],
                                        session_id=spec.get("domain", {}).get("session_id"),
                                        offset=args.get("offset", 0), limit=limit, pointer=args.get("pointer"))
                    if value["object"].get("kind") in {"note", "topic"}:
                        if location := service.documents().saved_from(self.research, spec, value["object"]):
                            value["saved_from"] = location
                    from .knowledge.activity_access import record_read
                    record_read(service, value, scope=spec["scope"], operation_id=key,
                                session_id=spec.get("domain", {}).get("session_id"),
                                run_id=spec["run_id"], reader_id="agent:" + spec["run_id"])
                finally:
                    service.close()
        elif action == "related":
            value = universe.related(args["ref"], cursor=args.get("cursor"), limit=page_limit,
                                     direction=args.get("direction", "out"), predicate=args.get("predicate"),
                                     through=args.get("through"), target_history=args.get("target_history", False))
        elif action == "history":
            service = KnowledgeService(universe, state_path=self.storage.target(self.data_dir / "knowledge.sqlite", "knowledge"),
                                       gateway=self.gateway)
            try:
                value = service.annotate_files(universe.history(args["object_id"], cursor=args.get("cursor"), limit=page_limit))
            finally:
                service.close()
        elif action in {"ingest", "save", "reference", "investigate", "interpret", "acquire", "query", "search", "overview", "synthesize", "find", "entries", "map", *COVERAGE_ACTIONS, *KNOWLEDGE_TASK_ACTIONS, *LIBRARY_ACTIONS, *COLLECTION_ACTIONS, *CITATION_ACTIONS}:
            from .core.models import deferred_preparation, register_deferred
            service = KnowledgeService(universe, state_path=self.storage.target(self.data_dir / "knowledge.sqlite", "knowledge"),
                                       gateway=self.gateway, on_run_prepared=self._register,
                                       on_run_observed=self.on_run_observed, tool_catalog=self._knowledge_profile,
                                       model_preparation=lambda spec, cursor: deferred_preparation(self.research, spec, cursor),
                                       on_reading_prepared=lambda spec, cursor: register_deferred(self.research, spec, cursor),
                                       on_run_tools=self._advance_child_tools)
            try:
                reference_options = {}
                if action in {"cite", "save", "reference", "entries", "annotations", "annotate"} and (session_id := spec.get("domain", {}).get("session_id")):
                    from .knowledge.session_sources import source_scope
                    def reference_scope(ref):
                        return source_scope(service, spec["scope"], session_id, ref) or spec["scope"]
                    reference_options["reference_scope"] = reference_scope
                if action in CITATION_ACTIONS:
                    from .knowledge.citation_tools import handle
                    value = handle(service, args, scope=spec["scope"], **reference_options)
                elif action == "reference":
                    from .knowledge.reference_tools import handle
                    value = handle(service, args, scope=spec["scope"], command_id=key, **reference_options)
                elif action in LIBRARY_ACTIONS:
                    from .knowledge.library_tools import handle
                    value = handle(service, {**args, "limit": page_limit}, scope=spec["scope"], command_id=key,
                                   **reference_options)
                elif action in COLLECTION_ACTIONS:
                    from .knowledge.collection_tools import handle
                    value = handle(service, {**args, "limit": page_limit}, scope=spec["scope"], command_id=key)
                elif action == "save":
                    missing = {"kind", "title", "text"} - args.keys()
                    if missing:
                        raise ValueError(f"knowledge save requires kind, title and complete text; missing: {', '.join(sorted(missing))}. "
                            "Put the new Markdown document in text. expected_file_text (legacy working_text) is only "
                            "the existing file used to resolve a conflict. Revisions also supply base_ref.")
                    service.workspace_root = spec["workspace_root"]
                    saving = {name: args[name] for name in ("kind", "title", "text", "base_ref", "sources", "relations", "metadata", "profile", "citations", "working_text") if name in args}
                    if "expected_file_text" in args:
                        if "working_text" in args and args["working_text"] != args["expected_file_text"]:
                            raise ValueError("expected_file_text and legacy working_text specify different existing file contents")
                        saving["working_text"] = args["expected_file_text"]
                    if "path" in args:
                        from .knowledge_access import source_path
                        from pathlib import Path
                        directory = ("." if args["path"].startswith(("Knowledge/notes/", "Universe/topics/"))
                                     else spec.get("working_directory", "."))
                        saving["path"] = source_path(args["path"], spec["workspace_root"],
                            directory, gateway=self.gateway).relative_to(Path(spec["workspace_root"]).resolve()).as_posix()
                    value = service.documents(**reference_options).save_from_run(self.research, spec, command_id=key, **saving)
                elif action == "entries":
                    read_scope = reference_options["reference_scope"](args["ref"]) if reference_options else spec["scope"]
                    value = service.collection_entries(args["ref"], scope=read_scope, path=args.get("path", ""),
                                                       cursor=args.get("cursor"), limit=args.get("limit", 50))
                elif action in KNOWLEDGE_TASK_ACTIONS:
                    from .knowledge.task_tools import handle
                    value = handle(service, self.research, spec, call)
                    if value is None:
                        if action == "wait":
                            from .support_results import wait_notice
                            notice = wait_notice(self.research, spec, "knowledge", args["task_id"])
                            if notice:
                                return tool_result(call, notice)
                        return None
                    if action == "wait" and value.get("result_ref") is not None:
                        from .support_results import publish_knowledge
                        receipt = service.tasks().current_receipt(args["task_id"], scope=value["scope"],
                                                                  session_id=value["session_id"])
                        value = publish_knowledge(self.research, receipt)
                elif action in COVERAGE_ACTIONS:
                    from .knowledge.coverage_access import handle
                    value = handle(service, args, scope=spec["scope"], operation_id=key)
                    if action == "gap_search" and value["status"] == "pending":
                        return None
                elif action == "overview":
                    from .knowledge.overview_access import prepare, ready
                    try:
                        value = service.get_overview(key, scope=spec["scope"])
                    except KeyError:
                        value = prepare(service, self.research, spec, args, key, self._model)
                    if not ready(value):
                        from .knowledge.dependencies import operation_blockers
                        blocked = operation_blockers(service, spec["scope"], key, "overview", research=self.research)
                        if not blocked:
                            return None
                        value = {**value, "blocked": blocked}
                elif action == "map":
                    from .knowledge.maps import read
                    service.workspace_root = spec["workspace_root"]
                    value = read(service, scope=spec["scope"],
                        session_id=spec["domain"].get("session_id") if args.get("kind") == "session" else None,
                        cursor=args.get("cursor"), limit=page_limit)
                elif action == "synthesize":
                    from .knowledge.synthesis_access import prepare, ready
                    try:
                        value = service.get_synthesis(key, scope=spec["scope"])
                    except KeyError:
                        value = prepare(service, self.research, spec, args, key, self._model)
                    if not ready(value):
                        from .knowledge.dependencies import operation_blockers
                        blocked = operation_blockers(service, spec["scope"], key, "synthesis", research=self.research)
                        if not blocked:
                            return None
                        value = {**value, "blocked": blocked}
                elif action == "find":
                    kind, category, filters = args.get("kind"), args.get("category"), args.get("filter")
                    if kind is not None and (not isinstance(kind, str) or not kind.strip()):
                        raise ValueError("knowledge find kind must be a non-empty string")
                    value = service.find(args.get("query", ""), scope=spec["scope"], kind=kind,
                                         cursor=args.get("cursor"), limit=page_limit, category=category,
                                         library_filter=filters)
                    if (category is None and not filters
                            and kind in KNOWLEDGE_TOOL["input_schema"]["properties"]["category"]["enum"]
                            and value.get("index_coverage", {}).get("objects") == 0):
                        value["hint"] = (f'No visible objects have the exact kind "{kind}". '
                                         f'If you meant the category, use category="{kind}" and omit kind.')
                elif action == "search":
                    fields = next((tool.get("input_schema", {}).get("properties", {})
                                   for tool in spec.get("tools", []) if tool.get("name") == "knowledge"), {})
                    paged = {"operation_id", "offset"} <= fields.keys()
                    offset, limit = 0, KNOWLEDGE_PAGE_SIZE
                    if "operation_id" in args:
                        if {"query", "queries", "providers"} & args.keys():
                            raise ValueError("Read an accepted search with operation_id, without query, queries or providers")
                        offset, limit = args.get("offset", 0), args.get("limit", KNOWLEDGE_PAGE_SIZE)
                        if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 100:
                            raise ValueError("Search pages require offset >= 0 and limit 1..100")
                        value = service.get_search(args["operation_id"], scope=spec["scope"])
                        paged = True
                    else:
                        if "offset" in args:
                            raise ValueError("Read search pages with the accepted operation_id")
                        value = service.prepare_search(args.get("query"), queries=args.get("queries"),
                            scope=spec["scope"], operation_id=key, providers=args.get("providers"), limit=args.get("limit", 5))
                    if value["status"] == "pending":
                        return None
                    if paged:
                        total = len(value["results"])
                        value = {**value, "results": value["results"][offset:offset + limit], "total": total,
                            "next_offset": offset + limit if offset + limit < total else None,
                            "read": {"action": "search", "operation_id": value["operation_id"], "offset": offset, "limit": limit}}
                elif action == "acquire":
                    fields = next((tool.get("input_schema", {}).get("properties", {})
                                   for tool in spec.get("tools", []) if tool.get("name") == "knowledge"), {})
                    # A frozen older catalog cannot call the new page reader.
                    paged = bool(args.get("background") and {"operation_id", "after"} <= fields.keys())
                    after, limit = args.get("after", -1), args.get("limit", KNOWLEDGE_PAGE_SIZE)
                    if "operation_id" in args:
                        if args.get("sources") not in (None, []):
                            raise ValueError("Read an accepted acquisition with operation_id, without sources")
                        value = service.acquisition_items(args["operation_id"], scope=spec["scope"], after=after, limit=limit)
                        paged = True
                    else:
                        if "sources" not in args:
                            raise ValueError("knowledge acquire requires sources for a new acquisition; "
                                             "read an accepted acquisition with its operation_id")
                        after = -1
                        try:
                            value = (service.acquisition_items(key, scope=spec["scope"], limit=limit) if paged else
                                     service.poll_acquisition(key, scope=spec["scope"]))
                        except KeyError as error:
                            if error.args != (key,):
                                raise
                            from .knowledge_access import bind_sources
                            sources = bind_sources(args["sources"], spec["workspace_root"], spec.get("working_directory", "."), gateway=self.gateway)
                            value = service.prepare_acquisition(sources, scope=spec["scope"], operation_id=key,
                                interpretation_required=False, result_limit=limit if paged else None)
                        if value is None:
                            return None
                        if not paged and value["status"] == "pending":
                            if not any(item["status"] == "retryable_error" for item in value["items"]):
                                return None
                            value["waiting_reason"] = "source_retry"
                            paged = {"operation_id", "after"} <= fields.keys()
                    if paged:
                        value["read"] = {"action": "acquire", "operation_id": value["operation_id"],
                                         "after": after, "limit": limit}
                elif action == "query":
                    value = service.query(args.get("query", ""), scope=spec["scope"], cursor=args.get("cursor"),
                                          limit=page_limit, category=args.get("category"), kind=args.get("kind"),
                                          mode=args.get("mode", "auto"), include_history=args.get("include_history", False),
                                          library_filter=args.get("filter"))
                elif action == "ingest":
                    from .knowledge_access import source_path
                    if "path" not in args:
                        raise ValueError("knowledge ingest requires path to an existing local file; "
                                         "use acquire with sources to fetch URLs")
                    path = source_path(args["path"], spec["workspace_root"], spec.get("working_directory", "."), gateway=self.gateway)
                    if not path.is_file():
                        raise ValueError("Knowledge ingest requires an existing file at the supplied path relative to the current working directory")
                    value = service.ingest(path, scope=spec["scope"], operation_id=key,
                                           title=args.get("title"), kind=args.get("kind", "material"),
                                           object_id=args.get("object_id"), base_version=args.get("base_version"),
                                           sources=args.get("sources", []), metadata=args.get("metadata"),
                                           text_representation=args.get("text_representation"),
                                           interpretation_required=False)
                elif action == "investigate" and "inquiries" in args:
                    from .knowledge.inquiries import prepare, directory
                    task_ids = prepare(service, self.research, spec, args, key, self._child_tools(spec), self._model)
                    for task_id in task_ids:
                        self._assignment("knowledge", task_id, spec, call)
                    from .knowledge.maintenance import KnowledgeMaintenance
                    KnowledgeMaintenance(service).register(spec["scope"])
                    owner = {"scope": spec["scope"], "session_id": spec["domain"].get("session_id")}
                    value = directory(service.tasks(), task_ids, owner)
                else:
                    if action == "investigate" and args.get("requirements"):
                        from .knowledge.coverage_access import prepare_inquiry
                        prepare_inquiry(service, args, scope=spec["scope"], operation_id=key, task_id=key)
                    try:
                        task = service.get_task(key)
                    except KeyError:
                        from .knowledge.delegation import inquiry
                        if action == "investigate" and "materials" in args:
                            from .knowledge.inquiries import selected_materials
                            args = {**args, "materials": selected_materials(service, self.research, spec, args["materials"])}
                        actor, child_spec = inquiry(self.research, spec, args, key,
                                                    self._child_tools(spec), self._model)
                        service.tasks().prepare(key, child_spec, operation_id=key, actor=actor)
                    else:
                        actor = task["actor"]
                        service.tasks().prepare(key, task["spec"], operation_id=key, actor=actor)
                    if action == "investigate":
                        from .knowledge.maintenance import KnowledgeMaintenance
                        KnowledgeMaintenance(service).register(spec["scope"])
                    self._assignment("knowledge", key, spec, call, mode="background" if args.get("background") else "tool")
                    owner = {"scope": spec["scope"], "session_id": spec["domain"].get("session_id")}
                    value = service.tasks().advance(key, include_receipt=True, **owner)
                    if value["snapshot"] is not None:
                        self._observe(value["snapshot"], actor)
                    if value["status"] not in {"completed", "failed", "cancelled"}:
                        from .knowledge.dependencies import model_blockers
                        blocked = model_blockers(service, value["snapshot"], research=self.research)
                        if args.get("background") or blocked:
                            return tool_result(call, {**{name: value[name] for name in ("task_id", "run_id", "status", "result_ref")},
                                **({"blocked": blocked} if blocked else {})})
                        from .support_results import wait_notice
                        notice = wait_notice(self.research, spec, "knowledge", key)
                        return tool_result(call, notice) if notice else None
                    from .support_results import publish_knowledge
                    value = publish_knowledge(self.research, value)
            finally:
                service.close()
        else:
            raise ValueError("Unknown Knowledge action")
        try:
            from .knowledge.session_sources import record_result
            record_result(self.storage.target(self.data_dir / "knowledge.sqlite", "knowledge"), spec, call, value,
                          universe=universe)
            if action == "read":
                if args["ref"].get("kind") == "long_memory_raw":
                    from .long_memory.model_view import reference
                    value = {**value, "ref": reference(value["ref"])}
                if isinstance(value.get("text"), str):
                    value.pop("data_base64", None)
            from .knowledge.task_catalog import for_model
            value = for_model(value, spec)
            failed = (action in {"search", "gap_search", "acquire", "ingest", "investigate", "interpret", "overview", "synthesize"}
                      and value.get("status") in {"failed", "not_configured", "unavailable"})
            result = tool_result(call, knowledge_result_view(action, value, detailed=args.get("detail") == "detailed",
                                                           working_directory=spec.get("working_directory", ".")), error=failed)
            result["content"].extend(native_content)
            return result
        except (ValueError, KeyError, UniverseError) as error:
            if isinstance(error, UniverseError) and error.code not in {"not_found", "invalid_request", "conflict"}:
                raise
            from .knowledge.task_catalog import KnowledgeResultError
            raise KnowledgeResultError("Knowledge result preparation failed; the original call is retained.") from error
