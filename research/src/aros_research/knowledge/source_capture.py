from contextlib import AbstractContextManager, contextmanager
from dataclasses import replace
import json
import os
from pathlib import Path, PurePosixPath

from .archive_source import Archive
from .download import DownloadError, copy_stream


def workspace_path(acquirer, path):
    try:
        return Path(path).relative_to(acquirer.workspace_root).as_posix()
    except ValueError as error:
        raise DownloadError("source_scope", "Knowledge source must be inside the user workspace") from error


@contextmanager
def directory_source(acquirer, source, staging, check_lock):
    if acquirer.gateway is None or acquirer.workspace_root is None:
        yield LocalDirectory(Path(source["path"]))
        return
    retained = staging / "directory-source.tar"
    if not retained.exists():
        check_lock()
        with acquirer.gateway.capture_directory(workspace_path(acquirer, source["path"]),
                max_bytes=acquirer.limits.max_bytes, timeout=acquirer.limits.timeout) as response:
            copy_stream(response, retained, replace(acquirer.limits, max_bytes=None))
        check_lock()
    with CapturedDirectory(retained) as reader:
        yield reader


class LocalDirectory(AbstractContextManager):
    def __init__(self, root):
        self.root = root

    def inventory(self):
        from .collections import _inventory
        return _inventory(self.root)

    def open(self, entry):
        return (self.root / entry["path"]).open("rb")

    def check(self, entry, stream=None):
        from .collections import _signature
        actual = (self.root / entry["path"]).lstat() if stream is None else os.fstat(stream.fileno())
        if _signature(actual) != entry["signature"]:
            raise DownloadError("source_changed", "Collection changed during capture: " + entry["path"])

    def __exit__(self, *exc):
        return None


class CapturedDirectory(AbstractContextManager):
    def __init__(self, path):
        self.archive = Archive(path, "tar")

    def __enter__(self):
        self.archive.__enter__()
        try:
            entries = self.archive.inventory()
            self.members = {entry["path"]: entry for entry in entries}
            self.entries = []
            for entry in sorted(entries, key=lambda item: PurePosixPath(item["path"]).parts):
                if entry.get("error"):
                    raise DownloadError(entry["error"]["code"], entry["error"]["message"])
                member = self.archive.members[entry["member_index"]]
                signature = json.loads(member.pax_headers["aros.source_signature"])
                saved = {name: entry[name] for name in ("path", "kind", "mode", "target") if name in entry}
                if entry["kind"] == "file":
                    saved["size_bytes"] = entry["size_bytes"]
                self.entries.append({**saved, "signature": signature})
            self.by_path = {entry["path"]: entry for entry in self.entries}
        except BaseException:
            self.archive.__exit__(None, None, None)
            raise
        return self

    def inventory(self):
        return self.entries

    def open(self, entry):
        return self.archive.open(self.members[entry["path"]])

    def check(self, entry, stream=None):
        if entry != self.by_path.get(entry["path"]):
            raise DownloadError("source_changed", "Collection differs from its captured source: " + entry["path"])

    def __exit__(self, *exc):
        return self.archive.__exit__(*exc)
