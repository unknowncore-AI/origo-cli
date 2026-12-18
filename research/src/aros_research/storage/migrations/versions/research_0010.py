"""Optional Step limits and authoritative Session roots, retaining existing work."""
from alembic import op
import sqlalchemy as sa

revision = "research_0010"
down_revision = "research_0009"
branch_labels = None
depends_on = None

# Parent-table replacement needs FK enforcement suspended by the migration
# owner outside the transaction, with a full FK check before commit.
sqlite_rebuild_tables = True


def upgrade():
    for table in ("research_sessions", "research_cycles"):
        with op.batch_alter_table(table) as batch:
            batch.alter_column("max_steps", existing_type=sa.BigInteger(), nullable=True)
            if table == "research_sessions":
                batch.add_column(sa.Column("session_directory", sa.Text(), nullable=True))
    op.execute(sa.text("""UPDATE research_sessions SET session_directory='Sessions/' || id
        WHERE working_directory='Sessions/' || id || '/workspace'"""))
    op.create_index("research_outbox_operation_pending", "research_outbox", ["operation", "state", "seq"])


def downgrade():
    raise NotImplementedError("Unbounded Step limits cannot be replaced with an invented allowance")
