"""Read ZIP/TAR members from a retained container, without filesystem extraction."""
from contextlib import AbstractContextManager
import bz2
import gzip
import json
import lzma
from pathlib import PurePosixPath
import stat
import tarfile
import zipfile

from ._storage import atomic_json
from .download import DownloadError


# Existing cache allowance for byte-limited imports; unlimited imports keep one
# full seekable copy instead of repeatedly expanding the compressed source.
MIN_TAR_CACHE_BYTES = 64 * 1024 * 1024


def archive_format(filename, media_type):
    name, media = filename.lower(), media_type.split(";", 1)[0].lower()
    if name.endswith(".zip") or media in {"application/zip", "application/x-zip-compressed"}:
        return "zip"
    if (name.endswith((".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz", ".tbz2", ".tar.xz", ".txz"))
            or media in {"application/x-tar", "application/x-gtar"}):
        return "tar"
    return None


def failure(code, message, **details):
    return {"code": code, "message": message, "retryable": False,
            **({"details": details} if details else {})}


def _path(name):
    path = PurePosixPath(name.replace("\\", "/"))
    if path.is_absolute() or ".." in path.parts or path.parts and ":" in path.parts[0]:
        raise ValueError("Archive member does not name a relative collection path")
    return path.as_posix() if path.parts else ""


class Archive(AbstractContextManager):
    def __init__(self, path, kind, *, max_bytes=None, indexed=False):
        self.path, self.kind = path, kind
        self.max_bytes = max_bytes
        self.indexed = indexed
        self.container = None
        self._members = None

    def __enter__(self):
        try:
            self._members = None
            self.container = zipfile.ZipFile(self.path) if self.kind == "zip" else self._open_tar()
            if not self.indexed or self.kind == "zip":
                _ = self.members
        except READ_ERRORS as invalid:
            if self.container is not None:
                self.container.close()
            self.discard_cache()
            raise DownloadError("archive_unavailable", str(invalid)) from invalid
        return self

    def __exit__(self, *exc):
        self.container.close()

    @property
    def members(self):
        if self._members is None:
            self._members = self.container.infolist() if self.kind == "zip" else self.container.getmembers()
        return self._members

    def discard_cache(self):
        if self.kind == "tar":
            for name in ("archive.tar", "archive-cache.json", "archive.part", "archive-cache.tmp"):
                (self.path.parent / name).unlink(missing_ok=True)

    def _open_tar(self):
        cached = self.path.parent / "archive.tar"
        metadata = self.path.parent / "archive-cache.json"
        source = _signature(self.path)
        skipped = False
        try:
            saved = json.loads(metadata.read_text(encoding="utf-8"))
            if isinstance(saved, dict) and saved.get("source") == source and saved.get("max_bytes") == self.max_bytes:
                skipped = saved.get("skipped", False)
                if not skipped and saved.get("cache") == _signature(cached):
                    return tarfile.open(cached, "r:")
        except READ_ERRORS:
            pass
        if not skipped:
            self.discard_cache()
        container = tarfile.open(self.path, "r:*")
        if skipped or not isinstance(container.fileobj, (gzip.GzipFile, bz2.BZ2File, lzma.LZMAFile)):
            return container
        temporary = cached.with_suffix(".part")
        try:
            # Only a disposable seekable copy: receipts and the retained original
            # remain authoritative. TAR headers count against this cache bound,
            # never against the existing member expansion allowance.
            container.fileobj.seek(0)
            size = 0
            with temporary.open("wb") as output:
                while block := container.fileobj.read(
                        65536 if self.max_bytes is None else min(65536, self.max_bytes - size + 1)):
                    size += len(block)
                    if self.max_bytes is not None and size > self.max_bytes:
                        atomic_json(metadata, {"source": source, "max_bytes": self.max_bytes, "skipped": True})
                        return container
                    output.write(block)
            temporary.replace(cached)
            atomic_json(metadata, {"source": source, "max_bytes": self.max_bytes, "cache": _signature(cached)})
            opened = tarfile.open(cached, "r:")
        except READ_ERRORS:
            # A failed optional cache must not turn readable members into an
            # archive-wide failure (e.g. a damaged compression trailer).
            self.discard_cache()
            return container
        finally:
            temporary.unlink(missing_ok=True)
        container.close()
        return opened

    def open(self, entry):
        if self.kind == "tar" and "tar_data_offset" in entry:
            # The initial inventory already parsed PAX/GNU headers. Reuse its
            # exact data layout; stdlib still handles sparse ranges and reads.
            member = tarfile.TarInfo(entry["path"])
            member.size = entry["size_bytes"]
            member.offset_data = entry["tar_data_offset"]
            member.sparse = entry.get("tar_sparse")
            return self.container.extractfile(member)
        member = self.members[entry["member_index"]]
        return self.container.open(member) if self.kind == "zip" else self.container.extractfile(member)

    def inventory(self):
        entries = {}
        for number, member in enumerate(self.members):
            name = member.filename if self.kind == "zip" else member.name
            if not name or name in {".", "./"}:
                continue
            try:
                path, error = _path(name), None
            except ValueError as invalid:
                path = name.replace("\\", "/")
                error = failure("archive_member_path", str(invalid), name=name)
            if not path:
                continue
            entry = {"path": path, "member_index": number}
            if self.kind == "zip":
                mode = member.external_attr >> 16
                entry.update(mode=stat.S_IMODE(mode), size_bytes=member.file_size,
                             kind="directory" if member.is_dir() else "symlink" if stat.S_ISLNK(mode) else "file")
                if entry["kind"] == "symlink" and error is None:
                    try:
                        with self.container.open(member) as stream:
                            target = stream.read(4097)
                        if len(target) > 4096:
                            raise ValueError("Archive link target exceeds 4096 bytes")
                        entry["target"] = target.decode("utf-8")
                    except (OSError, ValueError, RuntimeError, NotImplementedError, zipfile.BadZipFile) as invalid:
                        error = failure("archive_link_unavailable", str(invalid))
            else:
                entry.update(mode=member.mode, size_bytes=member.size,
                             kind="directory" if member.isdir() else "symlink" if member.issym() else "file")
                if member.issym():
                    entry["target"] = member.linkname
                elif member.islnk():
                    try:
                        target = self.container.getmember(member.linkname)
                        seen = {member.name}
                        while target.islnk():
                            if target.name in seen:
                                raise ValueError("Archive hard-link targets form a loop")
                            seen.add(target.name)
                            target = self.container.getmember(target.linkname)
                        if not target.isfile():
                            raise ValueError("Archive hard-link target is not a regular file")
                        entry.update(size_bytes=target.size, target=member.linkname)
                    except (KeyError, ValueError) as invalid:
                        error = failure("archive_link_unavailable", str(invalid), target=member.linkname)
                elif not (member.isdir() or member.isfile()):
                    error = failure("archive_member_type", "Archive member is not a regular file, directory or link")
                elif member.isfile():
                    entry["tar_data_offset"] = member.offset_data
                    if member.sparse is not None:
                        entry["tar_sparse"] = member.sparse
            if error:
                entry.update(kind="file", error=error)
            if path in entries:
                previous = entries[path]
                if previous["kind"] == entry["kind"] == "directory":
                    continue
                entry.update(kind="file", error=failure("archive_member_duplicate",
                    "Multiple archive members use the same collection path", path=path))
            entries[path] = entry
        # Containers need not explicitly list their directories. Keep the same
        # navigable hierarchy as directory imports, without creating those paths.
        for entry in list(entries.values()):
            if entry.get("error"):
                continue
            for parent in reversed(PurePosixPath(entry["path"]).parents):
                path = parent.as_posix()
                if path == ".":
                    continue
                if path in entries and entries[path]["kind"] != "directory":
                    entry["error"] = failure("archive_member_parent", "Archive member parent is not a directory", parent=path)
                    break
                entries.setdefault(path, {"path": path, "kind": "directory", "mode": 0o755})
        return sorted(entries.values(), key=lambda entry: entry["path"])


def _signature(path):
    value = path.stat()
    return [value.st_dev, value.st_ino, value.st_size, value.st_mtime_ns, value.st_ctime_ns]


READ_ERRORS = (OSError, ValueError, RuntimeError, KeyError, EOFError, NotImplementedError,
               zipfile.BadZipFile, tarfile.TarError)
