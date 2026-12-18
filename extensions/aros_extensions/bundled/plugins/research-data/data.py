"""Read existing research datasets without importing or copying their contents."""
from __future__ import annotations

import base64
from contextlib import contextmanager
import csv
import math
from pathlib import Path, PureWindowsPath
import sqlite3
from urllib.parse import quote, unquote, urlencode, urlsplit


def _check(cancel):
    if cancel is not None and cancel.is_set():
        raise InterruptedError("Research data read cancelled")


def _integer(value, name, *, minimum=0, maximum=None):
    if type(value) is not int or value < minimum or maximum is not None and value > maximum:
        bound = f"{minimum}..{maximum}" if maximum is not None else f">= {minimum}"
        raise ValueError(f"{name} must be an integer in {bound}")


_READ_ACTIONS = {sqlite3.SQLITE_SELECT, sqlite3.SQLITE_READ, sqlite3.SQLITE_FUNCTION, sqlite3.SQLITE_RECURSIVE}
_SCHEMA_PRAGMAS = {"table_info", "table_xinfo", "table_list", "index_list", "index_info", "index_xinfo", "foreign_key_list"}
_VALUE_PRAGMAS = {"database_list", "collation_list", "compile_options", "pragma_list", "function_list", "module_list",
                  "schema_version", "user_version", "application_id", "data_version", "encoding", "query_only"}


def _read_only(action, first, second, database, origin):
    if action == sqlite3.SQLITE_PRAGMA:
        allowed = first.lower() in _SCHEMA_PRAGMAS or first.lower() in _VALUE_PRAGMAS and second is None
        return sqlite3.SQLITE_OK if allowed else sqlite3.SQLITE_DENY
    if action == sqlite3.SQLITE_FUNCTION and (second or "").lower() == "load_extension":
        return sqlite3.SQLITE_DENY
    return sqlite3.SQLITE_OK if action in _READ_ACTIONS else sqlite3.SQLITE_DENY


def _value(value):
    if isinstance(value, bytes):
        return {"type": "bytes", "base64": base64.b64encode(value).decode("ascii")}
    if isinstance(value, float) and not math.isfinite(value):
        label = "NaN" if math.isnan(value) else "Infinity" if value > 0 else "-Infinity"
        return {"type": "float", "value": label}
    return value


def _database_uri(path):
    parameters = {"mode": "ro"}
    if isinstance(path, PureWindowsPath):
        drive = path.drive.removeprefix("\\\\?\\")
        if len(drive) == 2 and drive[0].isascii() and drive[0].isalpha() and drive[1] == ":":
            # SQLite's long-path VFS handles local drives without mistaking a
            # verbatim prefix for a network path during WAL locking.
            if path.drive.startswith("\\\\?\\"):
                path = PureWindowsPath(str(path)[4:])
            parameters["vfs"] = "win32-longpath"
    name = path.as_posix()
    # Keep UNC names in the URI path; SQLite does not accept a server authority.
    uri = "file:" + ("//" if name.startswith("//") else "") + quote(name, safe="/:")
    return uri + "?" + urlencode(parameters)


class ResearchData:
    """Paths are relative to one Research root; workspace:/// URIs also work.

    Arrays retain duplicate column names and original cell positions. CSV's
    first logical record is its header; subsequent records are never converted,
    padded, or treated as missing values. Row and column limits are 1..1000.
    """

    def __init__(self, root):
        self.root = Path(root).expanduser().resolve(strict=True)
        if not self.root.is_dir():
            raise NotADirectoryError(str(self.root))

    def _path(self, path):
        raw = str(path)
        if raw.startswith("workspace:///"):
            uri = urlsplit(raw)
            if uri.netloc or uri.query or uri.fragment:
                raise ValueError("Use a workspace:/// path without a query or fragment")
            raw = unquote(uri.path[1:], errors="strict")
            if Path(raw).is_absolute():
                raise ValueError("Workspace URI must be relative to the Research root")
        elif "://" in raw:
            raise ValueError("Only local paths and workspace:/// URIs are supported")
        resolved = (self.root / raw).resolve(strict=True)
        if not resolved.is_relative_to(self.root):
            raise ValueError("Path is outside the Research root")
        if not resolved.is_file():
            raise ValueError("Dataset must be a regular file")
        return resolved, "workspace:///" + quote(resolved.relative_to(self.root).as_posix(), safe="/")

    @contextmanager
    def _database(self, path, cancel):
        _check(cancel)
        db = sqlite3.connect(_database_uri(path), uri=True, isolation_level=None)
        try:
            if cancel is not None:
                db.set_progress_handler(lambda: int(cancel.is_set()), 1000)
            db.execute("PRAGMA query_only=ON")
            db.set_authorizer(_read_only)
            yield db
            _check(cancel)
        except sqlite3.Error:
            _check(cancel)
            raise
        finally:
            db.close()

    def tables(self, path, *, cancel=None) -> dict:
        """List main-database tables/views and declared columns, not table data."""
        _check(cancel)
        path, source = self._path(path)
        tables = []
        with self._database(path, cancel) as db:
            objects = db.execute("""SELECT name,type,sql FROM sqlite_schema
                WHERE type IN ('table','view') AND name NOT GLOB 'sqlite_*' ORDER BY name""")
            for name, kind, sql in objects:
                _check(cancel)
                columns = []
                for row in db.execute('SELECT cid,name,type,"notnull",dflt_value,pk,hidden FROM pragma_table_xinfo(?,?)',
                                      (name, "main")):
                    _check(cancel)
                    columns.append(dict(cid=row[0], name=row[1], type=row[2], not_null=bool(row[3]),
                                        default=row[4], pk=row[5], hidden=row[6]))
                tables.append(dict(name=name, type=kind, sql=sql, columns=columns))
        return {"source": source, "tables": tables, "truncated": False}

    def query(self, path, sql, parameters=None, limit=200, *, cancel=None) -> dict:
        """Execute one read-only statement and fetch at most limit + 1 rows.

        SQLite binds positional sequences or named mappings itself. Truncation
        indicates more result rows, not a total count or a reusable SQL cursor.
        """
        _integer(limit, "limit", minimum=1, maximum=1000)
        _check(cancel)
        path, source = self._path(path)
        with self._database(path, cancel) as db:
            cursor = db.execute(sql, () if parameters is None else parameters)
            if cursor.description is None:
                raise ValueError("SQL must return a result set")
            columns = [item[0] for item in cursor.description]
            page = cursor.fetchmany(limit + 1)
            _check(cancel)
            rows = [[_value(value) for value in row] for row in page[:limit]]
        return {"source": source, "columns": columns, "rows": rows, "limit": limit, "truncated": len(page) > limit}

    def rows(self, path, offset=0, limit=200, delimiter=None, encoding="utf-8-sig", *,
             column_offset=0, column_limit=200, cancel=None) -> dict:
        """Page CSV/TSV logical records, including quoted multiline fields.

        Default delimiter is TAB for .tsv, comma otherwise; no sniffing or type
        inference. Offsets count data records, not bytes or physical lines. A
        page reads only the header, skipped records and one lookahead record.
        """
        _integer(offset, "offset")
        _integer(limit, "limit", minimum=1, maximum=1000)
        _integer(column_offset, "column_offset")
        _integer(column_limit, "column_limit", minimum=1, maximum=1000)
        _check(cancel)
        path, source = self._path(path)
        if delimiter is None:
            delimiter = "\t" if path.suffix.lower() == ".tsv" else ","
        if not isinstance(delimiter, str) or len(delimiter) != 1 or delimiter in "\r\n":
            raise ValueError("delimiter must be one character other than a newline")

        def lines(stream):
            for line in stream:
                _check(cancel)
                yield line

        with path.open(encoding=encoding, newline="") as stream:
            reader = csv.reader(lines(stream), delimiter=delimiter, strict=True)
            header = next(reader, [])
            for _ in range(offset):
                _check(cancel)
                if next(reader, None) is None:
                    break
            end = column_offset + column_limit
            width = len(header)
            records = []
            for _ in range(limit):
                _check(cancel)
                row = next(reader, None)
                if row is None:
                    break
                width = max(width, len(row))
                records.append(row[column_offset:end])
            has_more = next(reader, None) is not None
        _check(cancel)
        columns_truncated = width > end or bool(width and column_offset)
        return {"source": source, "columns": header[column_offset:end], "rows": records,
                "offset": offset, "limit": limit, "next_offset": offset + len(records) if has_more else None,
                "has_more": has_more, "truncated": has_more or columns_truncated, "delimiter": delimiter,
                "encoding": encoding, "column_offset": column_offset, "column_limit": column_limit,
                "columns_truncated": columns_truncated}
