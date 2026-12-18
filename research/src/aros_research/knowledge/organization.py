"""One finite organization contribution for imported or selected materials."""
from copy import deepcopy
import json
from pathlib import Path

from ._storage import encoded, normalize_scope, visible_scope
from .client import UniverseNotFound
from .model_view import result_view
from .overview_prompt import input_capacity


INSTRUCTIONS = """Organize the supplied materials around their subjects, methods, findings
and conditions. affected_documents are existing accounts linked to these
sources or earlier versions; update the affected understanding. Keep source
claims distinct from your synthesis and retain unread ranges.

""" + Path(__file__).with_suffix(".md").read_text(encoding="utf-8")


def operation(acquisition_id):
    return acquisition_id + ":organize"


def request(value):
    if "materials" in value:
        from .organization_selection import request as selected_request
        return selected_request(value)
    if "topic_ref" in value:
        from .organization_update import request as topic_request
        return topic_request(value)
    if set(value) - {"acquisition_id", "acquisition_scope", "title"}:
        raise ValueError("Organization uses an existing acquisition, not new execution configuration")
    if not isinstance(value.get("acquisition_id"), str) or not value["acquisition_id"].strip():
        raise ValueError("Organization requires acquisition_id")
    result = deepcopy(value)
    if "acquisition_scope" in result:
        result["acquisition_scope"] = normalize_scope(result["acquisition_scope"])
    if "title" in result and (not isinstance(result["title"], str) or not result["title"].strip()):
        raise ValueError("title must be nonempty text")
    return result


def _inputs(knowledge, saved_request, scope):
    from .automatic import annotate
    source_scope = saved_request.get("acquisition_scope", scope)
    if not visible_scope(source_scope, scope, exact_scope=knowledge.exact_scope):
        raise KeyError(saved_request["acquisition_id"])
    acquisition = annotate(knowledge, knowledge._acquirer().get(saved_request["acquisition_id"], scope=source_scope),
                           include_organization=False)
    inputs, waiting = _material_inputs(acquisition["items"])
    return inputs, waiting or acquisition["status"] == "pending"


def _material_inputs(items):
    waiting = False
    inputs = []
    for item in items:
        if not item.get("material"):
            inputs.append({name: item[name] for name in ("ordinal", "status", "error") if name in item})
            continue
        reading = item.get("semantic_representation") or {}
        if reading and reading["status"] not in {"ready", "partial", "failed", "cancelled", "unavailable"}:
            waiting = True
        view = result_view("acquire", {"items": [item]})["items"][0]
        projected = {name: value for name, value in view.items()
                     if name in {"ordinal", "status", "material", "representation", "parsing", "collection", "error"}}
        # Keep a compact source catalog, not the full reading result in a new
        # prefix. The overview itself remains readable through its exact ref.
        semantic = view.get("semantic_representation") or {}
        if "result" in semantic:
            semantic = semantic["result"] or {}
        projected["semantic_representation"] = {
            name: semantic[name] for name in ("overview_ref", "coverage", "material_identity")
            if semantic and name in semantic}
        if reading:
            projected["semantic_representation"]["status"] = reading["status"]
        inputs.append(projected)
    return inputs, waiting


def _coverage(inputs, documents):
    linked = {encoded(ref) for document in documents for ref in document["source_refs"]}
    missing, limited = 0, 0
    for item in inputs:
        reading = item.get("semantic_representation") or {}
        refs = {encoded(item[name]["ref"]) for name in ("material", "representation")
                if item.get(name) and item[name].get("ref")}
        if reading.get("overview_ref"):
            refs.add(encoded(reading["overview_ref"]))
        if (item.get("collection") or {}).get("manifest_ref"):
            refs.add(encoded(item["collection"]["manifest_ref"]))
        missing += not bool(refs & linked)
        coverage = reading.get("coverage") or {}
        complete_reading = (reading.get("status") == "ready" and coverage.get("status") == "complete"
                            and coverage.get("source_parsing", {}).get("status") == "ready")
        limited += not complete_reading and (item.get("status") not in {"ready", "downloaded"}
                    or (item.get("parsing") or {}).get("status") in {"partial", "failed", "unavailable"}
                    or reading.get("status", "ready") != "ready")
    return missing, limited


def _coverage_reason(total, missing, limited):
    reasons = []
    if missing:
        reasons.append(f"{missing} of {total} selected materials have no saved or existing document linked to this contribution.")
    if limited:
        reasons.append(f"Parsing or reading remains incomplete for {limited} of {total} selected materials.")
    return " ".join(reasons)


def _incomplete_reason(inputs, documents):
    return _coverage_reason(len(inputs), *_coverage(inputs, documents))


def result(tasks, row):
    if "topic_ref" in json.loads(row["request_json"]):
        from .organization_update import result as topic_result
        return topic_result(tasks, row)
    knowledge, task_id = tasks.knowledge, tasks._child_id(row)
    scope = json.loads(row["scope_json"])
    if not knowledge.tasks().has(task_id, scope=scope, session_id=None):
        from .organization_views import result as batch_result
        return batch_result(tasks, row)
    return _legacy_result(knowledge, task_id, scope, json.loads(row["request_json"]))


def _legacy_result(knowledge, task_id, scope, request):
    value = knowledge.tasks().get(task_id, scope=scope)
    status = {"completed": "ready", "ready": "running", "paused": "waiting"}.get(value["status"], value["status"])
    projected = {name: value[name] for name in (
        "task_id", "run_id", "planned_run_id", "native_created", "waiting_reason", "result_ref", "content", "assets", "documents", "organization", "error")
        if name in value}
    if status == "ready":
        # Only this import and its persisted reading receipts, never a library
        # scan or the acquisition's recursive organization annotation.
        inputs, _ = _inputs(knowledge, request, scope)
        reason = _incomplete_reason(inputs, value.get("documents", []))
        if reason:
            status = "partial"
            projected["incomplete_reason"] = reason
    return {**projected, "status": status, "run_ids": [value["run_id"]] if value.get("run_id") else []}


def _document_input(value):
    """One callable reading handle; the stored source retains its full record."""
    result = deepcopy(value)
    if (isinstance(result.get("read"), dict) and result.get("ref") is not None
            and result["read"].get("ref") == result["ref"]):
        result.pop("ref")
    return result


def _material_input(value, spec):
    from ..workspace_layout import model_location
    result = deepcopy(value)
    for field in ("material", "representation"):
        record = result.get(field)
        if not isinstance(record, dict):
            continue
        # Index coverage describes search, not whether these retained sources
        # were read. Their actual parsing/reading coverage stays below.
        record.pop("index_coverage", None)
        if field == "representation":
            record.pop("library", None)  # Classification belongs to the original.
        file = record.get("file")
        if isinstance(file, dict) and isinstance(file.get("path"), str):
            path = (file["path"] if file.get("relative_to") == "working_directory" else
                    model_location(file["path"], spec.get("working_directory", ".")))
            record["file"] = {"path": path, "relative_to": "working_directory"}
    reading = result.get("semantic_representation") or {}
    coverage = reading.get("coverage")
    if (isinstance(coverage, dict) and result.get("parsing") is not None
            and coverage.get("source_parsing") == result["parsing"]):
        coverage.pop("source_parsing")
    if isinstance(result.get("affected_documents"), list):
        result["affected_documents"] = [_document_input(item) for item in result["affected_documents"]]
    return result


def _materials_message(knowledge, row, spec, inputs, *, suffix=None):
    from ..workspace_layout import model_location
    inputs = [_material_input(item, spec) for item in inputs]
    body = encoded({"materials": inputs})
    if len(body.encode("utf-8")) <= (input_capacity(spec) or 100000) // 2:
        return body
    # Large imports stay readable in full without becoming one oversized
    # initial model request. This is a task input, not a second material store.
    selected = "materials" in json.loads(row["request_json"])
    directory = f"Knowledge/buffer/{'organize' if selected else 'import'}-{row['sequence']}"
    path = directory + "/materials" + ("-" + suffix if suffix is not None else "") + ".jsonl"
    knowledge.gateway.ensure_directory(directory)
    knowledge.gateway.write_text(path, "\n".join(encoded(item) for item in inputs) + "\n")
    return encoded({"materials_file": model_location(path, spec.get("working_directory", ".")), "material_count": len(inputs),
                    "reading": "Read this material catalog progressively with the file tools; each line is one material. "
                               "Its exact original, parsed and overview references remain available through knowledge(read)."})


def advance(tasks, row, scope, check):
    knowledge, task_id = tasks.knowledge, tasks._child_id(row)
    value = None
    try:
        if "topic_ref" in json.loads(row["request_json"]):
            from .organization_update import advance as advance_topic
            advance_topic(tasks, row, scope, check)
        elif not knowledge.tasks().has(task_id, scope=scope, session_id=None):
            from .organization_batches import advance as advance_batches
            advance_batches(tasks, row, scope, check)
        else:
            knowledge.tasks().advance(task_id, scope=scope)
            value = result(tasks, row)
    except (ValueError, UniverseNotFound) as error:
        check()
        tasks._save(row["key"], "failed", error={"message": str(error)})
    else:
        if value is not None:
            check()
            tasks._save(row["key"], value["status"], result=value, error=value.get("error"))
    return tasks.get(row["operation_id"], scope=scope)


def continue_task(tasks, row, scope, command_id, check):
    """Explicit user continuation retains the logical task and its allowance."""
    knowledge, task_id = tasks.knowledge, tasks._child_id(row)
    child = knowledge.tasks()
    if not child.has(task_id, scope=scope, session_id=None):
        from .organization_batches import continue_task as continue_batches
        return continue_batches(tasks, row, scope, command_id, check)
    value = child.get(task_id, scope=scope)
    if value["status"] in {"completed", "failed", "cancelled"} and not value.get("result_ref"):
        # Finish the terminal receipt through its owner before choosing a successor.
        value = child.advance(task_id, scope=scope)
    saved = child._command_event(task_id, command_id)
    if saved and saved["kind"] == "continuation_requested":
        original = json.loads(saved["payload_json"])["request"]
        child.continue_task(task_id, original["message"], scope=scope, command_id=command_id,
                            source_run_id=original["source_run_id"])
    elif saved or not value.get("result_ref"):
        child.control(task_id, "resume", scope=scope, command_id=command_id)
    else:
        subject = "source revision" if "topic_ref" in json.loads(row["request_json"]) else "import"
        message = {"message_id": task_id + ":continue:" + command_id, "role": "user", "content": [{"type": "text", "text":
            f"Continue organizing the same {subject} from its saved documents, material readings and tool results. "
            "Address unfinished work without repeating completed saves, then return the contribution."}]}
        child.continue_task(task_id, message, scope=scope, command_id=command_id,
                            source_run_id=value.get("run_id") or value["planned_run_id"])
    check()
    value = result(tasks, row)
    tasks._save(row["key"], value["status"], result=value)
    return advance(tasks, row, scope, check)
