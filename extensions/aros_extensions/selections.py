"""A Run's selected complete packages, using the existing archive/operation owner.

Discovery stays live. Only an actual read creates a durable default selection;
it never changes installation heads, working trees or executable registrations.
"""
from __future__ import annotations

from contextlib import contextmanager
import errno
import hashlib
import json
import os
import shutil
import time
import uuid

from .packages import PackageConflict, PackageError, _content_manifest, _identity, _json


def _identity_for_run(run_id, kind, name):
    _identity(kind, name)
    if not isinstance(run_id, str) or not run_id:
        raise PackageError("Run package selection requires a trusted run_id")
    request = _json({"operation": "read_binding", "run_id": run_id, "kind": kind, "name": name})
    return "run-package:" + hashlib.sha256(request.encode()).hexdigest(), request


def _record(store, operation_id, request):
    row = store.db.execute("SELECT request,pending,result FROM operations WHERE operation_id=?",
                           (operation_id,)).fetchone()
    if row and row["request"] != request:
        raise PackageConflict("Run package selection belongs to another operation")
    return row


def _binding(store, run_id, kind, name):
    operation_id, request = _identity_for_run(run_id, kind, name)
    row = _record(store, operation_id, request)
    if row is None:
        return None
    if row["result"] is not None:
        return json.loads(row["result"])
    if store.read_only:
        raise PackageConflict("Run package selection needs extension service recovery")
    return store._finish(operation_id)


@contextmanager
def _package_lock(store, kind, name):
    # This file coordinates I/O only. The operation journal remains the sole
    # durable selection, and the OS releases this lock if its process exits.
    key = hashlib.sha256(_json([kind, name]).encode()).hexdigest()
    with (store.root / ".staging" / f"read-{key}.lock").open("a+b") as handle:
        if os.name == "nt":
            import msvcrt
            # Windows byte-range locks may extend past EOF; no shared lock-file
            # content needs initialization or publication.
            handle.seek(0)
            while True:
                try:
                    msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                    break
                except OSError as error:
                    if error.errno not in {errno.EACCES, errno.EAGAIN, errno.EDEADLK}:
                        raise
                    time.sleep(0.05)
            try:
                yield
            finally:
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl
            fcntl.flock(handle, fcntl.LOCK_EX)
            try:
                yield
            finally:
                fcntl.flock(handle, fcntl.LOCK_UN)


def _capture(store, kind, name, path, arguments):
    prior, source = store._package(kind, name, None)
    # A stale preview or invalid selected path must not bind a different tree.
    first = store.read(kind, name, path, **arguments)
    # Private reads retain content safety without requiring an edited package
    # to satisfy the metadata rules for installation/checkpoint publication.
    info = _content_manifest(source, kind=kind, name=name)
    tokens = {}
    for entry in info["entries"]:
        if entry["kind"] == "file":
            with store._open_path(source, entry["path"]) as fd:
                tokens[entry["path"]] = store._read_token(prior, None, entry["path"], os.fstat(fd))
    archive = None
    try:
        existing = store.db.execute(
            "SELECT receipt FROM history WHERE kind=? AND name=? AND json_extract(receipt,'$.digest')=? ORDER BY rowid DESC LIMIT 1",
            (kind, name, info["digest"])).fetchone()
        if existing:
            receipt = json.loads(existing[0])
        else:
            revision = uuid.uuid4().hex
            archive = store.root / ".versions" / revision
            shutil.copytree(source, archive, copy_function=store._copy_file, symlinks=True)
            if _content_manifest(archive, kind=kind, name=name)["digest"] != info["digest"]:
                raise PackageConflict("working package changed while being selected")
            store._sync_directories(archive)
            receipt = {**prior, "revision": revision, "digest": info["digest"],
                       "version_path": archive.relative_to(store.root).as_posix(), "files": info["entries"],
                       "source_revision": prior["revision"], "captured_at_ns": time.time_ns()}
            receipt.pop("installed_at_ns", None)
        if _content_manifest(source, kind=kind, name=name)["digest"] != info["digest"]:
            raise PackageConflict("working package changed while being selected")
        # Retain the live-token aliases with the choice, including other plugin
        # entrypoints selected concurrently and retries whose first reply was lost.
        store.read(kind, name, path, expected_token=first["token"],
                   offset=arguments["offset"], limit=arguments["limit"])
        if tokens[path] != first["token"]:
            raise PackageConflict("selected package file changed while being captured")
        return receipt, tokens, archive
    except BaseException:
        if archive is not None:
            shutil.rmtree(archive, ignore_errors=True)
        raise


def _select(store, run_id, kind, name, path, arguments):
    if store.read_only:
        raise PackageError("first Run package selection requires the extension service owner")
    operation_id, request = _identity_for_run(run_id, kind, name)
    # Different packages prepare concurrently. Readers of this package share
    # the first committed selection/archive without keeping SQLite locked while
    # hashing or copying a potentially large tree.
    with _package_lock(store, kind, name):
        row = _record(store, operation_id, request)
        if row is not None:
            return json.loads(row["result"]) if row["result"] is not None else store._finish(operation_id)
        archive = None
        try:
            revision = arguments.get("revision")
            if revision is None:
                receipt, tokens, archive = _capture(store, kind, name, path, arguments)
            else:
                store.read(kind, name, path, **arguments)
                receipt, _ = store._package(kind, name, revision)
                tokens = {}
            binding = {"ref": {"kind": kind, "name": name, "revision": receipt["revision"]},
                       "source_tokens": tokens}
            pending = {"operation": "read_binding", "receipt": receipt, "binding": binding}
            with store._transaction():
                store.db.execute("INSERT INTO operations VALUES(?,?,?,NULL)",
                                 (operation_id, request, _json(pending)))
        except BaseException:
            if archive is not None:
                shutil.rmtree(archive, ignore_errors=True)
            raise
        # A durable preparation owns the archive from here. A lost reply or
        # failed commit must leave it intact for recovery of these exact bytes.
        return store._finish(operation_id)


def commit(store, operation_id):
    """Complete a captured selection after loss; never recapture later edits."""
    row = store.db.execute("SELECT pending,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
    if row["result"] is not None:
        return json.loads(row["result"])
    prepared = row["pending"]
    pending = json.loads(prepared)
    receipt = pending["receipt"]
    archive = store._content_path(store.root, receipt["version_path"], directory=True)
    if _content_manifest(archive, kind=receipt["kind"], name=receipt["name"])["digest"] != receipt["digest"]:
        raise PackageConflict("selected package archive changed before its binding was committed")
    with store._transaction():
        row = store.db.execute("SELECT pending,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
        if row["result"] is not None:
            return json.loads(row["result"])
        if row["pending"] != prepared:
            raise PackageConflict("Run package selection changed during recovery")
        store.db.execute("INSERT OR IGNORE INTO history VALUES(?,?,?,?)",
                         (receipt["kind"], receipt["name"], receipt["revision"], _json(receipt)))
        store.db.execute("UPDATE operations SET pending=NULL,result=? WHERE operation_id=?",
                         (_json(pending["binding"]), operation_id))
    return pending["binding"]


def _view(store, value, binding, kind, name):
    current = store.current(kind, name)
    return {**value, "run_ref": binding["ref"] if binding else None,
            "current_ref": {"kind": kind, "name": name, "revision": None} if current else None,
            "current_base_revision": current["revision"] if current else None,
            "current_bundle_version": store._view(current, None)["bundle_version"] if current else None}


def read(store, run_id, kind, name, path, **arguments):
    binding = _binding(store, run_id, kind, name)
    if binding is None:
        binding = _select(store, run_id, kind, name, path, arguments)
    revision = arguments.get("revision")
    if revision is None:
        arguments["revision"] = binding["ref"]["revision"]
        if arguments.get("expected_token") == binding["source_tokens"].get(path):
            arguments["expected_token"] = None
    value = store.read(kind, name, path, **arguments)
    return _view(store, value, binding, kind, name)


def list_files(store, run_id, kind, name, **arguments):
    binding = _binding(store, run_id, kind, name)
    if arguments.get("revision") is None and binding is not None:
        arguments["revision"] = binding["ref"]["revision"]
    return _view(store, store.list_files(kind, name, **arguments), binding, kind, name)
