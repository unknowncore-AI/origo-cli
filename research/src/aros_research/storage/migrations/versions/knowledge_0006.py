"""Retain the owning model and allowance for automatic material interpretation."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0006"
down_revision = "knowledge_0005"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_acquisitions", sa.Column("interpretation_json", sa.Text()))
    op.add_column("knowledge_acquisitions", sa.Column("interpretation_ready", sa.Integer(), nullable=False, server_default="1"))


def downgrade():
    raise NotImplementedError("Retain pending material interpretation and its ownership")
