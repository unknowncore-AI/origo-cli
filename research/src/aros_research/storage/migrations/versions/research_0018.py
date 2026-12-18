"""Human-authored Spirit memory has no fabricated producer Run."""
from alembic import op
import sqlalchemy as sa

revision = "research_0018"
down_revision = "research_0017"
branch_labels = None
depends_on = None
sqlite_rebuild_tables = True


def upgrade():
    for name in ("research_spirit_memory", "research_spirit_memory_jobs"):
        with op.batch_alter_table(name) as batch:
            batch.alter_column("run_id", existing_type=sa.Text(), nullable=True)
    op.create_table("research_spirit_memory_files",
        sa.Column("session_id", sa.Text(), primary_key=True),
        sa.Column("revision", sa.BigInteger(), nullable=False),
        sa.Column("sha256", sa.Text(), nullable=False))
    op.create_table("research_spirit_memory_inputs",
        sa.Column("job_id", sa.Text(), primary_key=True),
        sa.Column("position", sa.BigInteger(), primary_key=True),
        sa.Column("command_id", sa.Text(), nullable=False),
        sa.Column("text", sa.Text(), nullable=False),
        sa.Column("source", sa.Text(), nullable=False),
        sa.UniqueConstraint("job_id", "command_id"))


def downgrade():
    raise NotImplementedError("Retain authored memory revisions and original task inputs")
