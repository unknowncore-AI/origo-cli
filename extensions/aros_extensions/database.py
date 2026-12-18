"""Extension-store SQLite addresses; no Research package dependency."""
from pathlib import Path, PureWindowsPath
import sqlite3
from urllib.parse import quote, urlencode


def connect(path: Path, *, read_only: bool):
    parameters = {"mode": "ro"} if read_only else {}
    if isinstance(path, PureWindowsPath):
        drive = path.drive.removeprefix("\\\\?\\")
        if len(drive) == 2 and drive[0].isascii() and drive[0].isalpha() and drive[1] == ":":
            # SQLite 3.53 mistakes verbatim local drives for UNC in WAL locks.
            # Select its long-path VFS without changing the store's path identity.
            if path.drive.startswith("\\\\?\\"):
                path = Path(str(path)[4:])
            parameters["vfs"] = "win32-longpath"
    address = str(path)
    if parameters:
        name = path.as_posix()
        address = "file:" + ("//" if name.startswith("//") else "") + quote(name, safe="/:")
        address += "?" + urlencode(parameters)
    return sqlite3.connect(address, uri=bool(parameters), timeout=10, isolation_level=None)
