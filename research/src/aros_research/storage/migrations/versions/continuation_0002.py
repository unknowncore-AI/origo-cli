"""Separate owner control receipts from the organizer's evolving record."""
from alembic import op
import sqlalchemy as sa

revision = "continuation_0002"
down_revision = "continuation_0001"
branch_labels = None
depends_on = None


def upgrade():
    if "owner_record" not in {column["name"] for column in sa.inspect(op.get_bind()).get_columns("continuation_jobs")}:
        op.add_column("continuation_jobs", sa.Column("owner_record", sa.Text(), nullable=False, server_default="{}"))


def downgrade():
    raise NotImplementedError("Continuation owner receipts are retained")
