"""Original history, memory batches and backend-native derived search indexes."""
from alembic import op
import sqlalchemy as sa
from sqlalchemy.dialects.postgresql import ARRAY, TSVECTOR

revision = "long_memory_0001"
down_revision = "auxiliary_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    existing = set(sa.inspect(bind).get_table_names())

    def create(name, *columns, ordered=False):
        if name not in existing:
            if ordered and bind.dialect.name == "postgresql":
                columns += (sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True),)
            op.create_table(name, *columns)

    def text(name, *, primary=False, nullable=False, default=None):
        return sa.Column(name, sa.Text(), primary_key=primary, nullable=nullable, server_default=default)

    def integer(name, default=None):
        return sa.Column(name, sa.BigInteger(), nullable=False, server_default=default)

    create("long_memory_sessions", text("session_id", primary=True), text("scope"), text("goal"),
           text("config"), integer("revision"), integer("enabled"), integer("source_revision", "0"),
           integer("dense_invalid", "0"), *(text(name, nullable=True) for name in
           ("active_job", "dense_job", "sparse_job", "published_job")), ordered=True)
    create("long_memory_sources", text("session_id", primary=True), text("source_key", primary=True),
           integer("position"), text("version_id"))
    create("long_memory_raw", text("version_id", primary=True), text("session_id"), text("source_key"),
           text("record"), text("coverage"), text("ref"), ordered=True)
    create("long_memory_jobs", text("job_id", primary=True), text("session_id"), text("kind"),
           integer("source_revision"), text("request"), text("status"), text("outputs", default="{}"),
           text("errors", default="{}"), text("publication_request", nullable=True),
           text("publication_ref", nullable=True), ordered=True)
    create("long_memory_retries", text("job_id", primary=True), text("command_id", primary=True))
    create("long_memory_batches", text("job_id", primary=True), text("batch_id", primary=True),
           text("module"), integer("level"), integer("position"), text("stage"), text("inputs"),
           integer("output_limit"), text("branch_id", nullable=True), text("output", nullable=True),
           text("error", nullable=True), text("parent_id", default=""), integer("split", "0"),
           sa.Column("input_limit", sa.BigInteger()), text("recovery", nullable=True))
    columns = {item["name"] for item in sa.inspect(bind).get_columns("long_memory_batches")}
    for column in (text("parent_id", default=""), integer("split", "0"),
                   sa.Column("input_limit", sa.BigInteger()), text("recovery", nullable=True)):
        if column.name not in columns:
            op.add_column("long_memory_batches", column)
    for name, table, fields in (
        ("long_memory_source_order", "long_memory_sources", ["session_id", "position"]),
        ("long_memory_batch_order", "long_memory_batches", ["job_id", "module", "level", "position"]),
        ("long_memory_batch_family", "long_memory_batches", ["job_id", "module", "parent_id", "level", "position"]),
    ):
        if name not in {item["name"] for item in sa.inspect(bind).get_indexes(table)}:
            op.create_index(name, table, fields)
    if "long_memory_jobs_pending" not in {item["name"] for item in sa.inspect(bind).get_indexes("long_memory_jobs")}:
        predicate = sa.text("status IN ('running','ready','publishing')")
        op.create_index("long_memory_jobs_pending", "long_memory_jobs", ["job_id"],
                        sqlite_where=predicate, postgresql_where=predicate)
    if bind.dialect.name == "postgresql":
        op.create_table("long_memory_search", text("version_id", primary=True),
                        sa.Column("words", TSVECTOR(), nullable=False),
                        sa.Column("grams", ARRAY(sa.Text()), nullable=False))
        op.create_index("long_memory_search_words", "long_memory_search", ["words"], postgresql_using="gin")
        op.create_index("long_memory_search_grams", "long_memory_search", ["grams"], postgresql_using="gin")
        return

    # Adopt the legacy external-content FTS indexes once. No original is rewritten.
    bind.exec_driver_sql("""CREATE VIEW IF NOT EXISTS long_memory_search_documents AS
        SELECT rowid,version_id,record AS text FROM long_memory_raw""")
    old = bind.exec_driver_sql("SELECT sql FROM sqlite_master WHERE name='long_memory_search'").fetchone()
    if old is None or "content='long_memory_search_documents'" not in old[0]:
        bind.exec_driver_sql("DROP TABLE IF EXISTS long_memory_search")
        bind.exec_driver_sql("""CREATE VIRTUAL TABLE long_memory_search USING fts5(
            version_id UNINDEXED, text, content='long_memory_search_documents', content_rowid='rowid')""")
        bind.exec_driver_sql("INSERT INTO long_memory_search(long_memory_search) VALUES('rebuild')")
    if not bind.exec_driver_sql("SELECT 1 FROM sqlite_master WHERE name='long_memory_substrings'").fetchone():
        bind.exec_driver_sql("""CREATE VIRTUAL TABLE long_memory_substrings USING fts5(
            version_id UNINDEXED, text, content='long_memory_search_documents',
            content_rowid='rowid', tokenize='trigram')""")
        bind.exec_driver_sql("INSERT INTO long_memory_substrings(long_memory_substrings) VALUES('rebuild')")
    bind.exec_driver_sql("""CREATE VIRTUAL TABLE IF NOT EXISTS long_memory_substring_terms
        USING fts5vocab(long_memory_substrings, 'instance')""")
    bind.exec_driver_sql("""CREATE TRIGGER IF NOT EXISTS long_memory_raw_substrings AFTER INSERT ON long_memory_raw
        BEGIN INSERT INTO long_memory_substrings(rowid,version_id,text)
            VALUES(new.rowid,new.version_id,new.record); END""")


def downgrade():
    raise NotImplementedError("Saved originals and memory coverage require a versioned database restore")
