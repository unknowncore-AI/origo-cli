from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import sqlite3
import tempfile
import unittest

from aros_research.storage.connection import connect
from aros_research.storage.sqlite_pool import SQLiteConnections


class SQLiteWriterTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = Path(directory.name) / "research.sqlite"
        self.owner = connect(self.path)
        self.addCleanup(self.owner.close)
        self.owner.execute("CREATE TABLE samples(value INTEGER)")
        self.pool = SQLiteConnections(self.path.parent)
        self.addCleanup(self.pool.close)

    def test_timeout_leaves_queue_and_connection_usable(self):
        with self.pool.use():
            other = connect(self.path)
        self.addCleanup(other.close)
        other.execute("PRAGMA busy_timeout=10")
        with self.owner.transaction(write=True):
            with self.assertRaises(sqlite3.OperationalError) as failure:
                with other.transaction(write=True):
                    self.fail("a second writer entered")
            self.assertEqual(failure.exception.sqlite_errorcode, sqlite3.SQLITE_BUSY)
            with other.transaction():
                self.assertEqual(other.execute("SELECT count(*) FROM samples").fetchone()[0], 0)
        with other.transaction(write=True):
            other.execute("INSERT INTO samples VALUES (1)")
        self.assertEqual(other.execute("PRAGMA busy_timeout").fetchone()[0], 10)

    def test_contending_writers_do_not_serialize_independent_files(self):
        def insert(i, path):
            with self.pool.use():
                db = connect(path)
                try:
                    with db.transaction(write=True):
                        db.execute("CREATE TABLE IF NOT EXISTS samples(value INTEGER)")
                        with db.transaction(write=True):
                            db.execute("INSERT INTO samples VALUES (?)", (i,))
                finally:
                    db.close()

        with ThreadPoolExecutor(max_workers=12) as pool:
            with self.owner.transaction(write=True):
                waiting = [pool.submit(insert, i, self.path) for i in range(10)]
                pool.submit(insert, -1, self.path.with_name("independent.sqlite")).result(timeout=3)
            for future in waiting:
                future.result()
        self.assertEqual([r[0] for r in self.owner.execute("SELECT value FROM samples ORDER BY value")],
                         list(range(10)))
