from __future__ import annotations

from functools import cache
from hashlib import sha256
from pathlib import Path
from threading import RLock

import sqlalchemy as sa
from alembic.config import Config
from alembic.environment import EnvironmentContext
from alembic.migration import MigrationContext
from alembic.script import ScriptDirectory


_ALEMBIC_CONTEXT = RLock()
_MIGRATIONS = Path(__file__).with_name("migrations")
_catalog = None


class _MigrationCatalog:
    def __init__(self, files):
        self.files = files
        self.scripts = ScriptDirectory(str(_MIGRATIONS))
        self.revisions = {script.revision for script in self.scripts.walk_revisions()}
        self.ancestors = cache(self._ancestors)

    def _ancestors(self, head):
        return frozenset(item.revision for item in self.scripts.iterate_revisions(head, "base"))

    def applied(self, current):
        return frozenset().union(*(self.ancestors(head) for head in current))

    def sqlite_rebuild(self, current, revision):
        return any(getattr(self.scripts.get_revision(item).module, "sqlite_rebuild_tables", False)
                   for item in self.ancestors(revision) - self.applied(current))

    def upgrade(self, connection, revision):
        config = Config()
        config.set_main_option("script_location", self.scripts.dir)
        config.attributes["connection"] = connection

        def steps(current, context):
            return self.scripts._upgrade_revs(revision, current)

        with _ALEMBIC_CONTEXT, EnvironmentContext(config, self.scripts, fn=steps, destination_rev=revision):
            self.scripts.run_env()


def _discover():
    global _catalog
    with _ALEMBIC_CONTEXT:
        files = {}
        for path in (_MIGRATIONS / "versions").glob("*.py"):
            stat = path.stat()
            files[path] = stat.st_mtime_ns, stat.st_size
        if _catalog is None or _catalog.files != files:
            _catalog = _MigrationCatalog(files)
        return _catalog


def _includes(current, revision):
    if not current:
        return False
    catalog = _catalog
    if catalog is None or not catalog.revisions.issuperset(current):
        catalog = _discover()
    return revision in catalog.applied(current)


def _current_heads(db):
    try:
        return tuple(db.connection.execute(sa.text("SELECT version_num FROM alembic_version")).scalars())
    except sa.exc.DBAPIError as error:
        if ((db.dialect == "sqlite" and str(error.orig) == "no such table: alembic_version")
                or (db.dialect == "postgresql" and getattr(error.orig, "sqlstate", None) == "42P01")):
            return ()
        raise


def _schema_lock_key(schema):
    return int.from_bytes(sha256(schema.encode()).digest()[:8], signed=True)


def migrate(db, revision: str):
    """Apply declared migrations, including legacy adoption, in one transaction."""
    if db.in_transaction:
        raise ValueError("Migrations must run outside domain transactions")
    upgraded = False
    with db.session():
        current = _current_heads(db)
        if _includes(current, revision):
            return
        catalog = _discover()
        catalog.scripts.get_revision(revision)
        rebuild = db.dialect == "sqlite" and catalog.sqlite_rebuild(current, revision)
        foreign_keys = db.execute("PRAGMA foreign_keys").fetchone()[0] if rebuild else None
        try:
            if rebuild:
                db.execute("PRAGMA foreign_keys=OFF")
            db.execute("BEGIN IMMEDIATE" if db.dialect == "sqlite" else "BEGIN")
            if db.dialect == "postgresql":
                key = _schema_lock_key(db.target.schema)
                db.execute(sa.select(sa.func.pg_advisory_xact_lock(key))).fetchone()
                db.connection.execute(sa.schema.CreateSchema(db.target.schema, if_not_exists=True))
            context = MigrationContext.configure(db.connection)
            current = context.get_current_heads()
            if revision not in catalog.applied(current):
                catalog.upgrade(db.connection, revision)
                upgraded = True
            if rebuild and db.execute("PRAGMA foreign_key_check").fetchone() is not None:
                raise RuntimeError("Foreign key violation after schema migration; upgrade rolled back")
            db.commit()
        except BaseException:
            db.rollback()
            raise
        finally:
            if rebuild:
                db.execute("PRAGMA foreign_keys=ON" if foreign_keys else "PRAGMA foreign_keys=OFF")
    if upgraded and db.dialect == "postgresql":
        db.engine.pool._invalidate(None, None, _checkin=False)
