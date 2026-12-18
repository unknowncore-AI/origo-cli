from alembic import op
import sqlalchemy as sa

revision = "knowledge_0035"
down_revision = "knowledge_0034"
branch_labels = None
depends_on = None


def upgrade():
    for table in ("knowledge_overviews", "knowledge_syntheses"):
        op.add_column(table, sa.Column("model_event_cursor", sa.BigInteger()))


def downgrade():
    for table in ("knowledge_overviews", "knowledge_syntheses"):
        op.drop_column(table, "model_event_cursor")
