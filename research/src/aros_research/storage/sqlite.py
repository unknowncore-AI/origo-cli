"""SQLite driver addresses, separate from persisted source-path identities."""
from pathlib import Path, PureWindowsPath
import sqlite3
from urllib.parse import quote, urlencode


def _address(path, *, readonly=False):
    parameters = {}
    if isinstance(path, PureWindowsPath):
        drive = path.drive.removeprefix("\\\\?\\")
        if len(drive) == 2 and drive[0].isascii() and drive[0].isalpha() and drive[1] == ":":
            # SQLite 3.53 treats verbatim local paths as UNC for WAL locking.
            # Its long-path VFS keeps long local names without that prefix.
            if path.drive.startswith("\\\\?\\"):
                path = PureWindowsPath(str(path)[4:])
            parameters["vfs"] = "win32-longpath"
    if readonly:
        parameters["mode"] = "ro"
    if not parameters:
        return str(path), False
    name = path.as_posix()
    # SQLite accepts UNC names in the URI path, not in its authority field.
    uri = "file:" + ("//" if name.startswith("//") else "") + quote(name, safe="/:")
    return uri + "?" + urlencode(parameters), True


def connect_sqlite(path, *, readonly=False, **options):
    if str(path) == ":memory:":
        return sqlite3.connect(":memory:", **options)
    database, uri = _address(Path(path).absolute(), readonly=readonly)
    return sqlite3.connect(database, uri=uri, **options)
