"""Owner transaction keys and explicit import receipts; neither advances research."""
from alembic import op
import sqlalchemy as sa

revision = "storage_0001"
down_revision = None
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("aros_storage_owners",
        sa.Column("kind", sa.Text, primary_key=True), sa.Column("id", sa.Text, primary_key=True))
    op.create_table("aros_storage_imports",
        sa.Column("cut_id", sa.Text, primary_key=True), sa.Column("source_path", sa.Text, nullable=False),
        sa.Column("manifest", sa.Text, nullable=False), sa.Column("imported_at", sa.Text, nullable=False))


def downgrade():
    raise RuntimeError("Storage migrations do not discard durable owner/import records")
