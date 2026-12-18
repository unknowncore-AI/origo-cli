"""Recoverable Session and project removal, separate from archive visibility."""
from alembic import op
import sqlalchemy as sa

revision = "research_0002"
down_revision = "research_0001"
branch_labels = None
depends_on = None


def upgrade():
    table = sa.Table("research_deleted_objects", sa.MetaData(),
        sa.Column("kind", sa.Text, primary_key=True),
        sa.Column("id", sa.Text, primary_key=True),
        sa.Column("revision", sa.BigInteger, nullable=False),
        sa.Column("deleted_at", sa.Text), sa.Column("batch_id", sa.Text))
    sa.Index("research_deleted_batch", table.c.batch_id, table.c.kind, table.c.id)
    table.create(op.get_bind(), checkfirst=True)


def downgrade():
    raise RuntimeError("Deleted research is retained for restoration")
