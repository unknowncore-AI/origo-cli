"""Expand a retained archive through ordinary acquisition and member receipts."""
from dataclasses import replace
import mimetypes

from ._storage import identity
from . import collection_manifest
from .archive_source import Archive, MIN_TAR_CACHE_BYTES, READ_ERRORS, failure
from .collection_capture import CapturedMembers
from .collections import description, publish_member
from .download import DownloadError, copy_stream
from .layout import category


def _object_id(original):
    return "knowledge-archive-" + identity(original["ref"])


def _files(acquirer, original, manifest, scope):
    if acquirer.workspace_root:
        from .files import MaterialFiles
        files = MaterialFiles(acquirer.universe, acquirer.state_path, acquirer.workspace_root)
        files.publish(original, scope=scope)
        files.publish(manifest, scope=scope)


def _result(base, manifest, unread, reused):
    return {**base, "status": "partial" if unread else "downloaded", "collection": description(manifest),
        "parsing": {"status": "partial" if unread else "ready", "basis": "archive_members",
                    "total_files": manifest["metadata"]["collection"]["file_count"], "unread_files": unread},
        "changed": base["changed"] or not reused, "reused": {**base["reused"], "collection": reused}}


def _capture(acquirer, key, index, progress, directory, check, kind, limit):
    frozen = progress.get("collection")
    cache_bytes = (max(MIN_TAR_CACHE_BYTES, acquirer.limits.max_bytes)
                   if acquirer.limits.max_bytes is not None else None)
    archive = Archive(directory / "original", kind, max_bytes=cache_bytes, indexed=frozen is not None)
    if frozen and frozen.get("captured"):
        archive.discard_cache()
        return limit
    with archive:
        if frozen is None:
            try:
                entries = archive.inventory()
            except READ_ERRORS as invalid:
                raise DownloadError("archive_unavailable", str(invalid)) from invalid
            frozen = progress["collection"] = {"format": 2, "archive": kind, "entries": entries,
                "size_bytes": sum(item.get("size_bytes", 0) for item in entries if item["kind"] == "file"),
                "captured_at": progress["captured_at"]}
        receipts = CapturedMembers(acquirer, key, index, progress, check)
        frozen = progress["collection"]
        available = (max(0, acquirer.limits.max_bytes - receipts.captured_bytes())
                     if acquirer.limits.max_bytes is not None else None)
        members = directory / "members"
        members.mkdir(exist_ok=True)
        for number, entry, _, _ in receipts.files(after=receipts.last("capture")):
            if limit == 0:
                return 0
            error, captured = entry.get("error"), None
            if error is None and available is not None and entry.get("size_bytes", 0) > available:
                error = failure("archive_expansion_limit", "Member exceeds the remaining archive expansion allowance",
                                max_bytes=acquirer.limits.max_bytes, remaining_bytes=available)
            if error is None:
                try:
                    with archive.open(entry) as stream:
                        captured = copy_stream(stream, members / str(number),
                            replace(acquirer.limits, max_bytes=max(1, available) if available is not None else None),
                            expected=entry["size_bytes"])
                    if available is not None:
                        available -= captured["size_bytes"]
                except READ_ERRORS as invalid:
                    error = failure(getattr(invalid, "code", "archive_member_unavailable"), str(invalid))
            receipts.save(number, capture={"error": error} if error else captured)
            if limit is not None:
                limit -= 1
        frozen["captured"] = True
        acquirer._save_progress(key, index, progress, check)
    archive.discard_cache()
    return limit


def _publish(acquirer, key, index, progress, directory, scope, check, limit):
    receipts = CapturedMembers(acquirer, key, index, progress, check)
    for number, entry, captured, record in receipts.files(after=receipts.last("record")):
        if limit == 0:
            return False
        if record is None:
            check()
            if captured.get("error"):
                record = {"error": captured["error"]}
            else:
                media = mimetypes.guess_type(entry["path"])[0] or "application/octet-stream"
                record = publish_member(acquirer, scope, captured, directory / "members" / str(number), media)
            receipts.save(number, record=record)
        if limit is not None:
            limit -= 1
    return True


def _manifest(acquirer, key, index, progress, scope, check):
    original = progress["material"]
    with acquirer._lock("archive", identity([scope, original["ref"]])) as check_archive:
        return _publish_manifest(acquirer, key, index, progress, scope, lambda: (check(), check_archive()))


def _publish_manifest(acquirer, key, index, progress, scope, check):
    receipts = CapturedMembers(acquirer, key, index, progress, check)
    frozen, original = progress["collection"], progress["material"]
    header = {"schema_version": 1, "kind": "material_collection", "title": original["title"], "scope": scope,
              "archive": {"format": frozen["archive"], "ref": original["ref"]}}
    if "manifest_intent" not in frozen:
        directory = acquirer.root / "staging" / key / str(index)
        content = collection_manifest.write(directory / collection_manifest.NAME, header, frozen, receipts, scope, check)
        object_id = _object_id(original)
        previous = acquirer._head(object_id, scope)
        frozen["manifest_reused"] = bool(previous and previous["sha256"] == content["sha256"])
        counts = {"schema_version": 1, "entry_count": content["entry_count"],
                  "file_count": content["file_count"], "size_bytes": frozen["size_bytes"]}
        metadata = {"collection": counts, "archive_ref": original["ref"], "material_type": "collection",
                    "category": category(original), "captured_at": frozen["captured_at"]}
        metadata["archive_reading"] = {"version": 1, "complete": content["complete"]}
        frozen["manifest_intent"] = {"command_id": f"knowledge-acquire:{key}:{index}:archive-collection",
            "scope": scope, "kind": "material", "object_id": object_id,
            "expected_version": previous["ref"]["version_id"] if previous else None,
            "title": original["title"] + ".collection.json", "source_path": content["source_path"],
            "sha256": content["sha256"], "media_type": "application/json",
            "metadata": metadata, "sources": [{"ref": original["ref"]}],
            "relations": [{"predicate": "derived_from", "target": original["ref"]}]}
        frozen["unread_files"] = content["unread_files"]
        if frozen["manifest_reused"]:
            frozen["manifest"] = previous
        acquirer._save_progress(key, index, progress, check)
    if "manifest" not in frozen:
        intent = frozen["manifest_intent"]
        receipt = acquirer.universe.publication_receipt(intent["command_id"], scope=scope)
        current = acquirer._head(intent["object_id"], scope) if receipt is None else None
        if receipt is not None:
            frozen["manifest"] = receipt
        elif current and current["sha256"] == collection_manifest.content_digest(intent):
            frozen.update(manifest=current, manifest_reused=True)
        else:
            # An earlier interrupted publication may predate another import of
            # the same original. Its body is frozen; only the parent head moves.
            intent["expected_version"] = current["ref"]["version_id"] if current else None
            acquirer._save_progress(key, index, progress, check)
            collection_manifest.ensure_file(intent, header, frozen, receipts, scope, check)
            check()
            frozen["manifest"] = collection_manifest.publish(acquirer.universe, intent)
        check()
        acquirer._save_progress(key, index, progress, check)
    _files(acquirer, original, frozen["manifest"], scope)
    return frozen["manifest"]


def capture(acquirer, key, index, progress, stage, scope, check, base, kind, *, member_limit=None):
    if "collection" not in progress:
        previous = acquirer._head(_object_id(base["material"]), scope)
        if previous and previous["metadata"].get("archive_reading") == {"version": 1, "complete": True}:
            _files(acquirer, base["material"], previous, scope)
            return _result(base, previous, 0, True)
    try:
        remaining = _capture(acquirer, key, index, progress, stage.parent, check, kind, member_limit)
    except DownloadError as invalid:
        return {**base, "status": "parse_failed", "parsing": {"status": "parse_failed",
            "error": failure("archive_unavailable", str(invalid))}}
    if not progress["collection"].get("captured") or not _publish(
            acquirer, key, index, progress, stage.parent, scope, check, remaining):
        return None
    manifest = _manifest(acquirer, key, index, progress, scope, check)
    frozen = progress["collection"]
    return _result(base, manifest, frozen["unread_files"], frozen["manifest_reused"])
