"""Reusable row views of retained workbooks; cell semantics stay with openpyxl."""
from contextlib import closing
import json
from pathlib import Path
import sqlite3

from ._storage import exclusive, identity


NOTE = "Worksheet values and formulas; no formula evaluation"


def _book(source, db):
    from openpyxl.reader.excel import ExcelReader
    from openpyxl.cell.text import Text
    from openpyxl.xml.constants import SHARED_STRINGS, SHEET_MAIN_NS
    from openpyxl.xml.functions import iterparse

    class Strings:
        def __getitem__(self, index):
            row = db.execute("SELECT value FROM shared_strings WHERE id=?", (index,)).fetchone()
            if row is None:
                raise IndexError(index)
            return row[0]

    class Reader(ExcelReader):
        def read_strings(self):
            content = self.package.find(SHARED_STRINGS)
            if content is None:
                return
            db.execute("CREATE TEMP TABLE shared_strings(id INTEGER PRIMARY KEY,value TEXT NOT NULL)")
            with self.archive.open(content.PartName[1:]) as stream:
                events = iterparse(stream, events=("start", "end"))
                _, root = next(events)
                index = 0
                for event, node in events:
                    if event == "end" and node.tag == "{" + SHEET_MAIN_NS + "}si":
                        value = Text.from_tree(node).content.replace("x005F_", "")
                        db.execute("INSERT INTO shared_strings VALUES(?,?)", (index, value))
                        index += 1
                        root.clear()
            self.shared_strings = Strings()

    reader = Reader(source, read_only=True, data_only=False)
    try:
        reader.read()
    except BaseException:
        reader.archive.close()
        raise
    return reader.wb


def _rows(path, db=None):
    from openpyxl import load_workbook
    with path.open("rb") as source:
        book = _book(source, db) if db is not None else load_workbook(source, read_only=True, data_only=False)
        try:
            for sheet in book:
                for number, row in enumerate(sheet.iter_rows(values_only=True), 1):
                    yield (f"sheet:{sheet.title}/row:{number}",
                           "\t".join("" if cell is None else str(cell) for cell in row))
        finally:
            book.close()


def _build(path, target):
    temporary = target.with_suffix(".building")
    temporary.unlink(missing_ok=True)
    try:
        with closing(sqlite3.connect(temporary)) as db:
            db.execute("PRAGMA journal_mode=OFF")
            db.execute("PRAGMA cache_size=-2048")
            db.execute("PRAGMA temp_store=FILE")
            db.execute("CREATE TABLE rows(unit INTEGER PRIMARY KEY,locator TEXT NOT NULL,text TEXT NOT NULL)")
            db.execute("CREATE TABLE result(total INTEGER NOT NULL,error TEXT)")
            count, error = 0, None
            with closing(_rows(path, db)) as rows:
                while True:
                    try:
                        locator, text = next(rows)
                    except StopIteration:
                        break
                    except (ImportError, OSError, sqlite3.Error, MemoryError):
                        raise
                    except Exception as failure:
                        error = {"code": type(failure).__name__, "message": str(failure)[:1000]}
                        break
                    db.execute("INSERT INTO rows VALUES(?,?,?)", (count, locator, text))
                    count += 1
            db.execute("INSERT INTO result VALUES(?,?)", (count, json.dumps(error) if error else None))
            db.commit()
        temporary.replace(target)
    finally:
        temporary.unlink(missing_ok=True)


def parse(path, parser, view, cache_dir=None):
    trim = parser["implementation"] == "2"
    if cache_dir is None:
        with closing(_rows(path)) as rows:
            for locator, text in rows:
                if not view.add(text, locator, trim=trim):
                    break
        return view.result(parser, note=NOTE)

    root = Path(cache_dir)
    root.mkdir(parents=True, exist_ok=True)
    key = identity(["xlsx-rows-1", parser["source_sha256"], parser["profile_fingerprint"]])
    target = root / (key + ".sqlite")
    with exclusive(root / (key + ".lock")):
        if not target.exists():
            _build(path, target)
    with closing(sqlite3.connect(target)) as db:
        db.execute("PRAGMA cache_size=-2048")
        total, error = db.execute("SELECT total,error FROM result").fetchone()
        view.seen = min(view.start["unit"], total)
        rows = db.execute("SELECT locator,text FROM rows WHERE unit>=? ORDER BY unit LIMIT ?",
                          (view.start["unit"], view.unit_limit + 1))
        for locator, text in rows:
            if not view.add(text, locator, trim=trim):
                return view.result(parser, note=NOTE)
        result = view.result(parser, note=NOTE if error is None else None)
        if error is not None:
            result.update(status="partial" if result["text"].strip() else "parse_failed", error=json.loads(error))
            result["coverage"]["source_exhausted"] = False
        return result
