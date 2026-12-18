"""Authored memory revisions, task inputs and editable file synchronization."""
from alembic import op
import sqlalchemy as sa

revision = "long_memory_0002"
down_revision = "long_memory_0001"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("long_memory_revisions",
        sa.Column("session_id", sa.Text(), primary_key=True),
        sa.Column("revision", sa.BigInteger(), primary_key=True),
        sa.Column("command_id", sa.Text(), nullable=False),
        sa.Column("request", sa.Text(), nullable=False),
        sa.Column("base_job", sa.Text(), nullable=False),
        sa.Column("modules", sa.Text(), nullable=False),
        sa.Column("bundle", sa.Text(), nullable=False),
        sa.Column("publication", sa.Text(), nullable=False),
        sa.Column("ref", sa.Text()),
        sa.Column("status", sa.Text(), nullable=False),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.UniqueConstraint("session_id", "command_id"))
    op.create_table("long_memory_inputs",
        sa.Column("job_id", sa.Text(), primary_key=True),
        sa.Column("position", sa.BigInteger(), primary_key=True),
        sa.Column("command_id", sa.Text(), nullable=False),
        sa.Column("message", sa.Text(), nullable=False),
        sa.Column("source", sa.Text(), nullable=False),
        sa.Column("receipt", sa.Text(), nullable=False),
        sa.UniqueConstraint("job_id", "command_id"))
    op.create_table("long_memory_files",
        sa.Column("session_id", sa.Text(), primary_key=True),
        sa.Column("module", sa.Text(), primary_key=True),
        sa.Column("ref", sa.Text(), nullable=False),
        sa.Column("sha256", sa.Text(), nullable=False))


def downgrade():
    raise NotImplementedError("Authored memory and original task inputs must be retained")
