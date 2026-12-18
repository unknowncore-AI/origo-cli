"""Stdio access to an existing Knowledge service; no second library or worker."""
from __future__ import annotations

import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import sys
from types import UnionType
from typing import Any, Literal, NotRequired, Union, get_args, get_origin, get_type_hints, is_typeddict
from urllib.parse import quote, urlencode
from urllib.request import HTTPRedirectHandler, build_opener

from aros_protocol import (KnowledgeBibliographyExportRequest, KnowledgeBibliographyImportRequest,
                           KnowledgeBibliographyReadRequest, KnowledgeBibliographySaveRequest,
                           KnowledgeAnnotationListRequest, KnowledgeAnnotationReadRequest,
                           KnowledgeAnnotationSaveRequest, KnowledgeLibraryListRequest,
                           KnowledgeLibraryReadRequest, KnowledgeLibraryUpdateRequest,
                           KnowledgeLibraryCollectionReadRequest, KnowledgeLibraryCollectionListRequest,
                           KnowledgeLibraryCollectionSaveRequest, KnowledgeLibraryMemberUpdateRequest,
                           KnowledgeCitationRenderRequest,
                           KnowledgeDocumentReadRequest, KnowledgeDocumentSaveRequest,
                           KnowledgeFindRequest, KnowledgeHistoryRequest, KnowledgeQueryRequest,
                           KnowledgeReadRequest, KnowledgeRelatedRequest, KnowledgeTaskResultRequest)
from ..client import HarnessError, HttpHarnessClient, _HarnessProxyHandler
from .bibliography_import import PAGE_SIZE as BIBLIOGRAPHY_PAGE_SIZE
from .model_view import PAGE_SIZE, result_view


def _schema(annotation):
    """Project generated wire types, without duplicating their field definitions."""
    origin, args = get_origin(annotation), get_args(annotation)
    if origin is NotRequired:
        return _schema(args[0])
    if is_typeddict(annotation):
        fields = get_type_hints(annotation, include_extras=True)
        return {"type": "object", "properties": {key: _schema(value) for key, value in fields.items()},
                "required": [key for key, value in fields.items() if get_origin(value) is not NotRequired],
                "additionalProperties": False}
    if origin is Literal:
        return {"enum": list(args)}
    if origin in (Union, UnionType):
        return {"anyOf": [_schema(value) for value in args]}
    if origin is list:
        return {"type": "array", "items": _schema(args[0])}
    if origin is dict:
        return {"type": "object", "additionalProperties": _schema(args[1])}
    if annotation is Any:
        return {}
    return {"type": {str: "string", int: "integer", float: "number", bool: "boolean", type(None): "null"}[annotation]}


OPERATIONS = {
    "knowledge_task_result": ("knowledge/tasks/{task_id}/result", KnowledgeTaskResultRequest, True,
        "Read one saved task result's materials, syntheses, documents or references. Keep source_run_id fixed and follow next_offset; continuing the task does not change this directory. Defaults to 20 items, at most 100."),
    "knowledge_find": ("universe/find", KnowledgeFindRequest, True,
        "Search retained sources, notes and topics by text or browse by category. Returns exact references and a continuation cursor."),
    "knowledge_query": ("knowledge/query", KnowledgeQueryRequest, True,
        "Find retained materials, notes, topics and references using keyword search and configured semantic/relationship retrieval. Returns exact source passages and a stable page cursor; indexing does not certify scientific reading coverage."),
    "knowledge_read": ("universe/read", KnowledgeReadRequest, True,
        "Read an exact retained source version. Follow next_offset for remaining content; a partial page is not the whole original."),
    "knowledge_document_read": ("knowledge/documents/read", KnowledgeDocumentReadRequest, True,
        "Read a note or topic's complete Markdown body before editing. Returns its exact version, editable path and links."),
    "knowledge_document_save": ("knowledge/documents/save", KnowledgeDocumentSaveRequest, False,
        "Create or revise a shared Markdown note or topic. Supply base_ref when editing and reuse command_id when retrying. Omitted sources/relations/metadata are preserved; conflicts retain both edits."),
    "knowledge_library_list": ("knowledge/library/list", KnowledgeLibraryListRequest, True,
        "Browse retained materials by favorite, classification labels or archive/trash status. Follow next_cursor; default browsing excludes trash."),
    "knowledge_library_read": ("knowledge/library/read", KnowledgeLibraryReadRequest, True,
        "Read the current object's management state, including library.revision, without changing its content. Parsed refs resolve to their original."),
    "knowledge_library_update": ("knowledge/library/update", KnowledgeLibraryUpdateRequest, False,
        "Organize the same object; parsed refs organize their original without changing content. add_labels/remove_labels merge with current labels without a prior read; additions win overlap. labels replaces all labels before these intents. Reuse command_id on retry; expected_revision is optional."),
    "knowledge_collection_list": ("knowledge/library/collections/list", KnowledgeLibraryCollectionListRequest, True,
        "Page root research collections, children of parent_ref, or collections already containing member_ref. Membership is shared by original and parsed refs; it does not copy sources."),
    "knowledge_collection_read": ("knowledge/library/collections/read", KnowledgeLibraryCollectionReadRequest, True,
        "Read a collection's title, metadata.description, parent and member/child counts before editing."),
    "knowledge_collection_save": ("knowledge/library/collections/save", KnowledgeLibraryCollectionSaveRequest, False,
        "Create or revise a research collection with title, description and parent_ref (null for a root). Use base_ref when editing and preserve command_id for retries. Changing a collection does not rewrite its members."),
    "knowledge_collection_member": ("knowledge/library/collections/member", KnowledgeLibraryMemberUpdateRequest, False,
        "Add or remove one existing source from a collection with present. Parsed refs resolve to their original. expected_revision refers to the membership receipt; preserve command_id for retries."),
    "knowledge_annotation_list": ("knowledge/annotations/list", KnowledgeAnnotationListRequest, True,
        "Read comments on an exact source version. Follow next_cursor even after an empty page; excerpts link to complete comments."),
    "knowledge_annotation_read": ("knowledge/annotations/read", KnowledgeAnnotationReadRequest, True,
        "Read a complete retained comment and its exact source quote/location before editing."),
    "knowledge_annotation_save": ("knowledge/annotations/save", KnowledgeAnnotationSaveRequest, False,
        "Save a comment on source_ref, optionally with the original quote/location. Supply base_ref to revise a comment; omitted title/anchor are retained on the same source. Original content is not modified."),
    "knowledge_bibliography_read": ("knowledge/bibliography/read", KnowledgeBibliographyReadRequest, True,
        "Read an exact reference's CSL metadata, citation key and attachment refs before editing or citing it. Original import files remain readable through its source refs."),
    "knowledge_bibliography_save": ("knowledge/bibliography/save", KnowledgeBibliographySaveRequest, False,
        "Create or revise bibliographic metadata in the same library. Read before editing and supply base_ref; preserve command_id on retry. Omitted attachments are retained."),
    "knowledge_bibliography_import": ("knowledge/bibliography/import", KnowledgeBibliographyImportRequest, False,
        "Import CSL JSON, BibTeX, RIS or EndNote XML in pages of at most 50 records. First call needs text; continue with the same command_id and format plus next_cursor. Whole-import progress and page outcomes are separate. This imports citations, not their full-text attachments."),
    "knowledge_bibliography_export": ("knowledge/bibliography/export", KnowledgeBibliographyExportRequest, True,
        "Export selected exact reference versions as CSL JSON, BibTeX, RIS or EndNote XML, retaining citation keys. Returns the requested file text and media type."),
    "knowledge_bibliography_render": ("knowledge/bibliography/render", KnowledgeCitationRenderRequest, True,
        "Render citations and a bibliography from a complete document_ref or full Markdown text with exact citation bindings. Never pass a paginated excerpt; this does not save edits."),
    "knowledge_bibliography_styles": ("knowledge/bibliography/styles", None, True,
        "List available CSL citation styles and the default style and locale."),
    "knowledge_history": ("universe/history", KnowledgeHistoryRequest, True,
        "Read retained versions of a knowledge object, newest first."),
    "knowledge_related": ("universe/related", KnowledgeRelatedRequest, True,
        "Follow typed, source-backed links to and from an exact knowledge version."),
}


class _NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, request, file, code, message, headers, new_url):
        # The configured account credential belongs only to its selected service.
        return None


class KnowledgeMCP:
    def __init__(self, client: HttpHarnessClient, *, project_id=None, shared_owner=None):
        if shared_owner and not project_id:
            raise ValueError("--shared-owner requires --project-id")
        self.client = client
        self.project_id = project_id
        self.shared_owner = shared_owner
        self._scope = None
        self.prefix = (f"/v1/shared-projects/{quote(shared_owner, safe='')}/{quote(project_id, safe='')}/research/"
                       if shared_owner else "/v1/research/")

    def scope(self):
        if self.shared_owner:
            return {}
        if self._scope is None:
            self._scope = dict(self.client.capabilities()["default_scope"])
            if self.project_id:
                self._scope["project_id"] = self.project_id
        return {"scope": dict(self._scope)}

    def tools(self):
        tools = []
        for name, (_, request, readonly, description) in OPERATIONS.items():
            schema = (_schema(request) if request is not None else
                      {"type": "object", "properties": {}, "required": [], "additionalProperties": False})
            if request is not None:
                schema["properties"].pop("scope")
                schema["required"].remove("scope")
            excluded = {"track_read", "command_id", "session_id"} if name == "knowledge_read" else set()
            for field in excluded:
                schema["properties"].pop(field, None)
            tools.append({"name": name, "description": description, "inputSchema": schema,
                          "annotations": {"readOnlyHint": readonly, "destructiveHint": False,
                                          "idempotentHint": True, "openWorldHint": False}})
        if not self.shared_owner:
            tools.extend([
                {"name": "knowledge_acquire", "description": "Import URLs, files on the Knowledge server, or retained refs. The existing background Knowledge worker reads and organizes them. Pass parsing.next_source unchanged for a further source range. Reuse command_id for retries; poll the returned operation with knowledge_acquisition_status.",
                 "inputSchema": {"type": "object", "required": ["command_id", "sources"], "additionalProperties": False,
                    "properties": {"command_id": {"type": "string", "minLength": 1}, "sources": {"type": "array", "minItems": 1,
                        "items": {"anyOf": [{"type": "string"}, {"type": "object", "properties": {
                            "url": {"type": "string"}, "path": {"type": "string"},
                            "ref": _schema(get_type_hints(KnowledgeReadRequest)["ref"]),
                            "parse_cursor": {"type": "object"}, "media_type": {"type": "string"},
                            "ocr": {"type": "string", "enum": ["off", "auto", "force"]}}}]}}}},
                 "annotations": {"readOnlyHint": False, "destructiveHint": False, "idempotentHint": True, "openWorldHint": True}},
                {"name": "knowledge_acquisition_status", "description": "Read import totals and one page of material results. Follow next_after when has_more is true; reread a pending item's page to see its result. This does not resubmit sources or start model work.",
                 "inputSchema": {"type": "object", "required": ["operation_id"], "additionalProperties": False,
                                 "properties": {"operation_id": {"type": "string", "minLength": 1},
                                                "after": {"type": "integer", "minimum": -1, "default": -1},
                                                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": PAGE_SIZE}}},
                 "annotations": {"readOnlyHint": True, "idempotentHint": True, "openWorldHint": False}},
            ])
        return tools

    def call(self, name, arguments):
        if not isinstance(arguments, dict) or "scope" in arguments:
            raise ValueError("Arguments must be an object; scope is selected by the configured connection")
        if name in OPERATIONS:
            path = OPERATIONS[name][0]
            if OPERATIONS[name][1] is None:
                if arguments:
                    raise ValueError(f"{name} takes no arguments")
                return result_view("bibliography_styles", self.client._json("/v1/research/" + path))
            if name == "knowledge_read" and {"track_read", "session_id", "command_id"} & arguments.keys():
                raise ValueError("External Agent source reads do not create human-reading events")
            payload = {**arguments, **self.scope()}
            if name == "knowledge_task_result":
                ident = quote(payload.pop("task_id"), safe="")
                query = {**payload.pop("scope", {}), **payload}
                result = self.client._json(self.prefix + "knowledge/tasks/" + ident + "/result?" + urlencode(query))
                return result_view("result", result)
            action = path.rsplit("/", 1)[-1]
            if path.startswith("knowledge/library/collections/"):
                action = "collection"
            elif path.startswith("knowledge/library/"):
                action = "organize" if action == "update" else "library"
            elif path.startswith("knowledge/annotations/"):
                action = {"list": "annotations", "save": "annotate", "read": "annotation_read"}[action]
            if path.startswith("knowledge/bibliography/"):
                action = "bibliography_" + action
                if action == "bibliography_import":
                    payload.setdefault("limit", BIBLIOGRAPHY_PAGE_SIZE)
            result = self.client._json(self.prefix + path, payload)
            return result_view(action, result)
        if not self.shared_owner and name == "knowledge_acquire":
            return result_view("acquire", self.client._json(self.prefix + "knowledge/acquisitions", {**arguments, **self.scope()}))
        if not self.shared_owner and name == "knowledge_acquisition_status":
            ident = quote(arguments["operation_id"], safe="")
            query = {**self.scope()["scope"], "after": arguments.get("after", -1), "limit": arguments.get("limit", PAGE_SIZE)}
            return result_view("acquire", self.client._json(self.prefix + "knowledge/acquisitions/" + ident + "/items?" + urlencode(query)))
        raise ValueError("Unknown Knowledge tool")


async def serve(bridge, *, incoming=None, outgoing=None):
    incoming = incoming or sys.stdin.buffer
    outgoing = outgoing or sys.stdout.buffer
    pending = {}

    def send(value):
        outgoing.write((json.dumps(value, ensure_ascii=False) + "\n").encode("utf-8"))
        outgoing.flush()

    async def respond(message):
        ident, method = message["id"], message.get("method")
        try:
            params = message.get("params", {})
            if not isinstance(params, dict):
                raise ValueError("params must be an object")
            if method == "initialize":
                version = params.get("protocolVersion")
                result = {"protocolVersion": version if version in {"2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"} else "2025-11-25",
                          "capabilities": {"tools": {}}, "serverInfo": {"name": "aros-knowledge", "version": "0.1.0"}}
            elif method == "ping":
                result = {}
            elif method == "tools/list":
                result = {"tools": bridge.tools()}
            elif method == "tools/call":
                value = await asyncio.to_thread(bridge.call, params["name"], params.get("arguments", {}))
                result = {"content": [{"type": "text", "text": json.dumps(value, ensure_ascii=False)}], "isError": False}
            else:
                send({"jsonrpc": "2.0", "id": ident, "error": {"code": -32601, "message": "Method not supported"}})
                return
            send({"jsonrpc": "2.0", "id": ident, "result": result})
        except (HarnessError, OSError, ValueError, TypeError, KeyError) as error:
            detail = error.error if isinstance(error, HarnessError) else {"code": "knowledge_request_failed", "message": str(error)}
            if method == "tools/call":
                send({"jsonrpc": "2.0", "id": ident, "result": {"isError": True,
                    "content": [{"type": "text", "text": json.dumps({"error": detail}, ensure_ascii=False)}]}})
            else:
                send({"jsonrpc": "2.0", "id": ident, "error": {"code": -32602, "message": str(error)}})
        finally:
            pending.pop(ident, None)

    reader = ThreadPoolExecutor(max_workers=1, thread_name_prefix="knowledge-mcp-stdin")
    try:
        while line := await asyncio.get_running_loop().run_in_executor(reader, incoming.readline):
            try:
                message = json.loads(line)
                if not isinstance(message, dict) or message.get("jsonrpc") != "2.0":
                    raise ValueError("Expected a JSON-RPC object")
                if "id" in message:
                    ident = message["id"]
                    if not isinstance(ident, (str, int)) or ident in pending:
                        raise ValueError("Invalid or active request ID")
                    pending[ident] = asyncio.create_task(respond(message))
                elif message.get("method") == "notifications/cancelled":
                    task = pending.get(message.get("params", {}).get("requestId"))
                    if task:
                        task.cancel()
            except (ValueError, TypeError):
                send({"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Invalid JSON-RPC message"}})
        if pending:
            await asyncio.gather(*list(pending.values()), return_exceptions=True)
    finally:
        reader.shutdown(wait=False)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default=os.environ.get("AROS_URL", "http://127.0.0.1:8780"))
    parser.add_argument("--token-file", type=Path)
    parser.add_argument("--project-id")
    parser.add_argument("--shared-owner")
    args = parser.parse_args()
    token = args.token_file.read_text().strip() if args.token_file else os.environ.get("AROS_TOKEN", "")
    client = HttpHarnessClient(args.url, bearer_token=token)
    client._opener = build_opener(_HarnessProxyHandler(), _NoRedirect())
    asyncio.run(serve(KnowledgeMCP(client, project_id=args.project_id, shared_owner=args.shared_owner)))


if __name__ == "__main__":
    main()
