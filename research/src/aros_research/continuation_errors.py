from http.client import HTTPException
import json
import sqlite3
import subprocess
from urllib.error import HTTPError, URLError

from .client import HarnessError
from .knowledge import UniverseError
from .knowledge.task_catalog import KnowledgeResultError
from .storage.locks import OperationBusy


def category(error):
    if isinstance(error, OperationBusy):
        return "resource"
    if isinstance(error, KnowledgeResultError | json.JSONDecodeError):
        return "contract"
    if isinstance(error, HarnessError):
        if error.error.get("code") == "snapshot_source_changed":
            return "resource"
        return "network" if error.status in {408, 429, 502, 503, 504} else "internal"
    if isinstance(error, HTTPError):
        return "network" if error.code in {408, 429, 502, 503, 504} else "internal"
    if isinstance(error, UniverseError) and error.code in {"transport_error", "unavailable", "timeout"}:
        return "network"
    if isinstance(error, UniverseError) and error.code == "database_error" and str(error) in {
            "database is locked", "database table is locked"}:
        return "contention"
    if isinstance(error, TimeoutError | ConnectionError | URLError | HTTPException):
        return "network"
    if isinstance(error, subprocess.TimeoutExpired):
        return "resource"
    cause = getattr(error, "orig", error)
    if getattr(cause, "sqlstate", None) in {"40001", "40P01", "55P03", "53300"}:
        return "resource"
    if isinstance(cause, sqlite3.OperationalError):
        code = getattr(cause, "sqlite_errorcode", 0)
        if code & 255 in {sqlite3.SQLITE_BUSY, sqlite3.SQLITE_LOCKED}:
            return "contention"
    return "internal"
