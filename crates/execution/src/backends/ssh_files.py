import fcntl
import heapq
from pathlib import Path, PurePosixPath
import stat
import tempfile


def remote_regular_file(path):
    descriptor = os.open(path, os.O_RDONLY | os.O_NONBLOCK)
    if not stat.S_ISREG(os.fstat(descriptor).st_mode):
        os.close(descriptor)
        raise ValueError("remote file operation requires a regular file")
    return os.fdopen(descriptor, "rb")


def remote_file_path(root, path):
    relative = PurePosixPath(path)
    if relative.is_absolute() or ".." in relative.parts:
        raise ValueError("remote file path must be relative to the selected workspace")
    root = Path(root).resolve()
    target = (root / str(relative)).resolve()
    if os.path.commonpath((root, target)) != str(root):
        raise ValueError("remote file path is outside the selected workspace")
    return target, str(relative)


def remote_file_entry(path, relative, follow=True):
    info = path.stat() if follow else path.lstat()
    kind = ("directory" if stat.S_ISDIR(info.st_mode) else
            "file" if stat.S_ISREG(info.st_mode) else
            "symlink" if stat.S_ISLNK(info.st_mode) else "other")
    return {"path": relative, "kind": kind, "size_bytes": info.st_size}


def remote_write_conflict(path, expected):
    if expected is None:
        return None
    actual = None
    try:
        digest = hashlib.sha256()
        with remote_regular_file(path) as existing:
            for block in iter(lambda: existing.read(1048576), b""):
                digest.update(block)
        actual = digest.hexdigest()
    except FileNotFoundError:
        pass
    if not (expected == "" and actual is None) and actual != expected:
        return {"conflict": actual}


def remote_file_operation(root, payload):
    path, relative = remote_file_path(root, payload["path"])
    operation = payload["op"]
    if operation == "file_stat":
        return remote_file_entry(path, relative)
    if operation == "file_list":
        limit = min(max(payload["max_entries"], 1), 1000)
        after = ""
        if payload.get("cursor"):
            cursor = json.loads(base64.urlsafe_b64decode(payload["cursor"]))
            if cursor["path"] != relative:
                raise ValueError("directory cursor belongs to another remote path")
            after = cursor["after"]
        with os.scandir(path) as children:
            names = heapq.nsmallest(limit + 1, (child.name for child in children if child.name > after))
        entries = []
        for name in names[:limit]:
            try:
                entries.append(remote_file_entry(path / name, str(PurePosixPath(relative) / name), follow=False))
            except FileNotFoundError:
                continue
        result = {"path": relative, "entries": entries}
        if len(names) > limit:
            result["next_cursor"] = base64.urlsafe_b64encode(json.dumps(
                {"path": relative, "after": names[limit - 1]}, separators=(",", ":"),
            ).encode()).decode()
        return result
    if operation == "file_read":
        offset, limit = payload["offset"], min(payload["max_bytes"], 1048576)
        with remote_regular_file(path) as source:
            info = os.fstat(source.fileno())
            source.seek(offset)
            data = source.read(min(limit, max(0, info.st_size - offset)))
        end = offset + len(data)
        return {"path": relative, "data": list(data), "offset": offset,
                "next_offset": end, "total_bytes": info.st_size, "truncated": end < info.st_size}
    if operation == "file_write":
        data = bytes(payload["data"])
        if len(data) > 1048576:
            raise ValueError("remote file write accepts at most one MiB")
        path.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as destination:
            temporary = Path(destination.name)
            try:
                destination.write(data)
                destination.flush()
                os.fsync(destination.fileno())
                destination.close()
                directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
                try:
                    fcntl.flock(directory, fcntl.LOCK_EX)
                    conflict = remote_write_conflict(path, payload.get("expected_sha256"))
                    if conflict is not None:
                        return conflict
                    os.replace(temporary, path)
                finally:
                    os.close(directory)
            finally:
                temporary.unlink(missing_ok=True)
        return {"path": relative, "sha256": hashlib.sha256(data).hexdigest(), "size_bytes": len(data)}
    raise ValueError("unknown remote file operation")
