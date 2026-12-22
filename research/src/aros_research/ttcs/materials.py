"""Complete frozen sources and capacity-aware, non-overlapping input views."""
from __future__ import annotations

import json
import mimetypes
from email.message import Message
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory

from aros_research.knowledge_access import source_path
from aros_research.context.measurement import measure
from ._runs import digest, encode, transaction


class MaterialError(ValueError):
    pass


def source_reference(source):
    reference = source["reference"]
    omitted = {"parsed", "locations", "input_version"}
    if source["has_original"]:
        omitted.update({"sha256", "parser"})
    if reference.get("input_version"):
        omitted.add("content_sha256")
    return {key: value for key, value in reference.items() if key not in omitted}


def content_block(block, location):
    if not isinstance(block, dict):
        raise MaterialError(f"{location} must be a content block object. "
                            'Use {"text": "..."} for inline text or context_files for file paths.')
    kind = block.get("type")
    if kind is None and isinstance(block.get("text"), str) and block.keys() <= {"type", "text"}:
        block, kind = {**block, "type": "text"}, "text"
    fields = {
        "text": {"type", "text"}, "image": {"type", "source", "detail"},
        "audio": {"type", "source", "transcript"}, "file": {"type", "source"},
        "native": {"type", "provider", "data"},
    }
    if not isinstance(kind, str) or kind not in fields:
        raise MaterialError(f"{location} needs type text, image, audio, file or native; plain text uses {{\"type\":\"text\",\"text\":\"...\"}}")
    if block.keys() - fields[kind]:
        raise MaterialError(f"{location} contains unsupported fields for a {kind} block")
    if kind == "text" and not isinstance(block.get("text"), str):
        raise MaterialError(f"{location}.text must be a string")
    if kind in {"image", "audio", "file"}:
        source = block.get("source")
        if not isinstance(source, dict) or any(not isinstance(source.get(key), str)
                for key in ("asset_id", "uri", "media_type")):
            raise MaterialError(f"{location}.source needs asset_id, uri and media_type strings")
        if source.keys() - {"asset_id", "uri", "media_type", "sha256", "size_bytes"}:
            raise MaterialError(f"{location}.source contains unsupported asset fields")
        if source.get("size_bytes") is not None and (type(source["size_bytes"]) is not int or source["size_bytes"] < 0):
            raise MaterialError(f"{location}.source.size_bytes must be a nonnegative integer")
        if source.get("sha256") is not None and not isinstance(source["sha256"], str):
            raise MaterialError(f"{location}.source.sha256 must be a string when supplied")
        for key in ("detail", "transcript"):
            if block.get(key) is not None and not isinstance(block[key], str):
                raise MaterialError(f"{location}.{key} must be a string")
    if kind == "native" and (not isinstance(block.get("provider"), str) or "data" not in block):
        raise MaterialError(f"{location} needs a provider string and native data")
    return block


def content_blocks(blocks, location):
    if not isinstance(blocks, (list, tuple)):
        raise MaterialError(f"{location} must be a content block array")
    return [content_block(block, f"{location}[{index}]") for index, block in enumerate(blocks)]


def input_fields(context=(), context_files=(), materials=()):
    content_blocks(context, "context")
    if not isinstance(context_files, (list, tuple)) or any(not isinstance(path, str) or not path.strip() for path in context_files):
        raise ValueError("context_files must be a list of nonempty paths")
    if not isinstance(materials, (list, tuple)) or any(not isinstance(item, dict) or not isinstance(item.get("ref"), dict)
            or not isinstance(item.get("content"), list) for item in materials):
        raise ValueError("materials require a source ref and a native content block array")
    for index, material in enumerate(materials):
        content_blocks(material["content"], f"materials[{index}].content")
    return {key: list(value) for key, value in
            (("context", context), ("context_files", context_files), ("materials", materials)) if value}


def source_requests(fields):
    return ([{"ref": {"kind": "inline_context"}, "content": fields["context"]}] if fields.get("context") else []) + [
        *fields.get("materials", []), *({"path": path} for path in fields.get("context_files", []))]


def _manifest(fields, sources):
    # Keep the caller's exact descriptors separately from parser-owned metadata.
    manifest, index = {}, 0
    if fields.get("context"):
        manifest["context"] = {"source_id": sources[index]}
        index += 1
    if fields.get("materials"):
        manifest["materials"] = [{**item, "content": {"source_id": sources[index + offset]}}
                                 for offset, item in enumerate(fields["materials"])]
        index += len(fields["materials"])
    if fields.get("context_files"):
        manifest["context_files"] = list(fields["context_files"])
    return manifest


def stage_submission(db, task_id, request):
    """Freeze supplied blocks in the accepting transaction. Files remain deferred."""
    if not request.get("context") and not request.get("materials"):
        return request
    sources = []
    for position, item in enumerate(source_requests({**request, "context_files": []})):
        ident = "source-" + str(position + 1)
        db.execute("""INSERT INTO ttcs_material_sources(task_id,source_id,position,reference,content)
            VALUES(:task,:source,:position,:reference,:content)""",
            {"task": task_id, "source": ident, "position": position,
             "reference": encode(item["ref"]), "content": encode(item["content"])})
        sources.append(ident)
    return {**request, **_manifest(request, sources), "submission_hash": digest(request)}


def stage_inputs(db, task_id, request, record, command_id, fields):
    """Reserve append-only source identities; file I/O stays in prepare()."""
    if not fields:
        return None, {}
    version = "input-" + digest([task_id, command_id])
    position = max(len(source_requests(request)), db.execute(
        "SELECT COALESCE(MAX(position)+1,0) FROM ttcs_material_sources WHERE task_id=:task",
        {"task": task_id}).fetchone()[0])
    sources = []
    for index, material in enumerate(source_requests(fields)):
        ident = version + "-source-" + str(index + 1)
        native = "path" not in material
        content = material["content"] if native else []
        reference = ({**material["ref"], "content_sha256": digest(content)} if native else {"path": material["path"]})
        reference.update(input_version=version, parsed=native)
        db.execute("""INSERT INTO ttcs_material_sources(task_id,source_id,position,reference,content)
            VALUES(:task,:source,:position,:reference,:content)""",
            {"task": task_id, "source": ident, "position": position + index,
             "reference": encode(reference), "content": encode(content)})
        sources.append(ident)
    manifest = _manifest(fields, sources)
    record.setdefault("input_versions", {})[version] = {
        "command_id": command_id, "sources": sources, "fields": manifest,
        "state": "preparing" if fields.get("context_files") else "ready", "error": None}
    return version, manifest


def restore_inputs(db, task_id, manifest):
    """Reconstruct the original native command fields, never a parsed substitute."""
    def content(reference):
        return json.loads(db.execute("SELECT content FROM ttcs_material_sources WHERE task_id=:task AND source_id=:source",
            {"task": task_id, "source": reference["source_id"]}).fetchone()[0])

    fields = dict(manifest)
    if "context" in fields:
        fields["context"] = content(fields["context"])
    if "materials" in fields:
        fields["materials"] = [{**item, "content": content(item["content"])} for item in fields["materials"]]
    return fields


def source_ids(request, record, branch_id):
    return [*("source-" + str(index + 1) for index in range(len(source_requests(request)))),
            *(ident for version in record["branches"][branch_id].get("input_versions", [])
              for ident in record["input_versions"][version]["sources"])]


def prepare_source(path, task_id, ident, position, material, request, version=None, *, gateway=None):
    """Capture and parse one source using the same primitive for submit/continue."""
    values = {"task": task_id, "source": ident}
    if isinstance(material.get("content"), dict):
        with transaction(path) as db:
            saved = db.execute("SELECT 1 FROM ttcs_material_sources WHERE task_id=:task AND source_id=:source", values).fetchone()
        if not saved or material["content"].get("source_id") != ident:
            raise MaterialError(f"Missing frozen material {ident}")
        return
    with transaction(path) as db:
        existing = db.execute("SELECT * FROM ttcs_material_sources WHERE task_id=:task AND source_id=:source", values).fetchone()
    if existing:
        position = existing["position"]
    if existing and json.loads(existing["reference"]).get("parsed", True):
        return
    if "path" in material:
        if existing is None or existing["original"] is None:
            reference, original = capture_file(material["path"], request, gateway=gateway)
            if version:
                reference["input_version"] = version
            with transaction(path, write=True, owner=("ttcs", task_id)) as db:
                db.execute("""INSERT INTO ttcs_material_sources(task_id,source_id,position,reference,content,original)
                    VALUES(:task,:source,:position,:reference,'[]',:original)
                    ON CONFLICT(task_id,source_id) DO UPDATE SET reference=excluded.reference,original=excluded.original
                    WHERE ttcs_material_sources.original IS NULL""",
                    {**values, "position": position, "reference": encode(reference), "original": original})
                existing = db.execute("SELECT * FROM ttcs_material_sources WHERE task_id=:task AND source_id=:source", values).fetchone()
        if json.loads(existing["reference"]).get("parsed", True):
            return
        saved = existing["reference"]
        reference, content = file_material(json.loads(saved), bytes(existing["original"]))
        with transaction(path, write=True, owner=("ttcs", task_id)) as db:
            db.execute("""UPDATE ttcs_material_sources SET reference=:reference,content=:content
                WHERE task_id=:task AND source_id=:source AND reference=:saved""",
                {**values, "reference": encode(reference), "content": encode(content), "saved": saved})
    else:
        with transaction(path, write=True, owner=("ttcs", task_id)) as db:
            db.execute("""INSERT INTO ttcs_material_sources(task_id,source_id,position,reference,content)
                VALUES(:task,:source,:position,:reference,:content) ON CONFLICT(task_id,source_id) DO NOTHING""",
                {**values, "position": position, "reference": encode(material["ref"]), "content": encode(material["content"])})


def capacity(branch):
    limits, routes = [], []
    for model in [branch["model"], *branch.get("fallback_models", [])]:
        window, output = model.get("context_window"), model.get("max_output_tokens")
        reserve = max(output or 0, window // 8) if window else None
        available = window - reserve - max(128, window // 20) if window else None
        if available is not None:
            if available <= 0:
                raise MaterialError("Model output reserve leaves no TTCS input capacity")
            limits.append(available)
        routes.append({"context_window": window, "output_reserve": reserve})
    return {"input_tokens": min(limits) if limits else None, "routes": routes}


def capture_file(name, request, *, gateway=None):
    """Capture once in the worker; subsequent preparation uses these bytes."""
    path = source_path(name, request["workspace_root"], request.get("working_directory", "."), gateway=gateway)
    original = path.read_bytes()
    reference = {"path": "workspace:///" + path.relative_to(Path(request["workspace_root"]).resolve()).as_posix(),
                 "byte_length": len(original), "parsed": False,
                 "sha256": sha256(original).hexdigest(),
                 "media_type": mimetypes.guess_type(path.name)[0] or "application/octet-stream"}
    return reference, original


def file_material(reference, original):
    """Reuse Knowledge parsers against frozen bytes, rejecting partial extraction."""
    reference = dict(reference)
    name = Path(reference["path"]).name
    media_type = reference["media_type"]
    from aros_research.knowledge.parsing import TEXT_SUFFIXES, descriptor, extract
    if Path(name).suffix.lower() in TEXT_SUFFIXES or media_type.startswith("text/") and "html" not in media_type:
        header = Message()
        header["Content-Type"] = media_type
        encoding = "utf-16" if original[:2] in {b"\xff\xfe", b"\xfe\xff"} else header.get_content_charset() or "utf-8-sig"
        return {**reference, "parsed": True}, [{"type": "text", "text": original.decode(encoding)}]
    from aros_research.knowledge.download import AcquisitionLimits
    limits = AcquisitionLimits(max_bytes=max(len(original), 64 * 1024 * 1024))
    with TemporaryDirectory(prefix="aros-ttcs-source-") as temporary:
        frozen = Path(temporary) / name
        frozen.write_bytes(original)
        parser = descriptor(frozen, name, media_type, limits)
        result = extract(frozen, parser, limits)
    if result["status"] != "ready" or result.get("coverage", {}).get("truncated"):
        raise MaterialError(f"Incomplete material {name}: {result['status']}; "
                            "acquire a complete parsed representation or supply native content blocks")
    reference.update(parsed=True, parser=result["parser"], coverage=result["coverage"],
                     locations=result["units"])
    return reference, [{"type": "text", "text": result["text"]}]


def block_view(blocks, item):
    block = blocks[item["block"]]
    if "start" in item:
        return {**block, "text": block["text"][item["start"]:item["end"]]}
    return block


def source_items(sources):
    return [{"source_id": source["source_id"], "block": index,
             **({"start": 0, "end": len(block["text"])} if block["type"] == "text" else {})}
            for source in sources for index, block in enumerate(source["content"])]


def pack(items, render, fits):
    return list(iter_pack(items, render, fits)) or [[]]


def iter_pack(items, render, fits):
    """Split only text, with offsets into frozen originals; media stays native."""
    if not fits([]):
        raise MaterialError("Original task, role, human inputs and tools leave no material input capacity")
    current = []
    for item in items:
        if fits([*current, item]):
            current.append(item)
            continue
        if current:
            yield current
            current = []
        if fits([item]):
            current = [item]
            continue
        if "start" not in item:
            raise MaterialError("An indivisible native content block does not fit; supply a bounded native view")
        start, end = item["start"], item["end"]
        while start < end:
            low, high = start, end
            while low < high:
                middle = (low + high + 1) // 2
                if fits([{**item, "start": start, "end": middle}]):
                    low = middle
                else:
                    high = middle - 1
            if low == start:
                raise MaterialError("No capacity remains for a complete source reference and one character")
            if low < end:
                text = render({**item, "start": start, "end": low})["text"]
                floor = len(text) * 3 // 5
                boundary = max(text.rfind(marker, floor) for marker in ("\n\n", "\n", " "))
                if boundary > 0:
                    low = start + boundary + 1
            yield [{**item, "start": start, "end": low}]
            start = low
    if current:
        yield current
