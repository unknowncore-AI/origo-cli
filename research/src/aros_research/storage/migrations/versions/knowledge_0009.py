"""Freeze synthesis publication intents before their immutable external write."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0009"
down_revision = "knowledge_0008"
branch_labels = None
depends_on = None


def upgrade():
    for table in ("knowledge_syntheses", "knowledge_synthesis_stages"):
        op.add_column(table, sa.Column("publication_request_json", sa.Text()))


def downgrade():
    raise NotImplementedError("Retain publication identities and their frozen contents")
