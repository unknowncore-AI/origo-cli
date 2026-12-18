"""Observe registered Markdown files through their existing document owner."""
from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import json_text

revision = "knowledge_0029"
down_revision = "knowledge_0028"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_document_files", sa.Column("scope_json", sa.Text()))
    op.add_column("knowledge_document_files", sa.Column("observation_json", sa.Text()))
    dialect = op.get_bind().dialect.name
    scope = json_text(dialect, "c.request_json", "scope")
    op.execute(sa.text(f"""UPDATE knowledge_document_files SET scope_json=(
        SELECT {scope} FROM knowledge_document_commands c
        WHERE c.root=knowledge_document_files.root AND c.path=knowledge_document_files.path
          AND c.result_ref_json=knowledge_document_files.file_ref_json LIMIT 1)"""))
    op.create_index("knowledge_document_file_scan", "knowledge_document_files", ["root", "key"])
    pending = sa.text(json_text(dialect, "observation_json", "state") + "='pending'")
    op.create_index("knowledge_document_file_pending", "knowledge_document_files", ["root", "key"],
                    sqlite_where=pending, postgresql_where=pending)


def downgrade():
    raise NotImplementedError("Retain working-file observations and document ownership")
