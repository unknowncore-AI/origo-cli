"""Keep immutable dialogue bodies separate from their mutable receipts."""
from alembic import op
import sqlalchemy as sa

revision = "research_0019"
down_revision = "research_0018"
branch_labels = None
depends_on = None
sqlite_rebuild_tables = True


def upgrade():
    op.create_table("research_dialogue_payloads",
        sa.Column("id", sa.Text(), sa.ForeignKey("research_dialogue_captures.id"), primary_key=True),
        sa.Column("payload", sa.Text(), nullable=False))
    op.execute("""INSERT INTO research_dialogue_payloads(id,payload)
        SELECT id,payload FROM research_dialogue_captures""")
    with op.batch_alter_table("research_dialogue_captures") as batch:
        batch.drop_column("payload")


def downgrade():
    raise NotImplementedError("Retain frozen dialogue bodies and publication receipts")
