"""Frozen TTCS materials and recoverable partition/synthesis dependencies."""
from alembic import op
import sqlalchemy as sa

revision = "ttcs_0002"
down_revision = "ttcs_0001"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("ttcs_material_plans",
        sa.Column("task_id", sa.Text, primary_key=True),
        sa.Column("state", sa.Text, nullable=False),
        sa.Column("control", sa.Text, nullable=False, server_default="resume"),
        sa.Column("record", sa.Text, nullable=False),
        sa.Column("error", sa.Text))
    op.create_table("ttcs_material_sources",
        sa.Column("task_id", sa.Text, primary_key=True),
        sa.Column("source_id", sa.Text, primary_key=True),
        sa.Column("position", sa.Integer, nullable=False),
        sa.Column("reference", sa.Text, nullable=False),
        sa.Column("content", sa.Text, nullable=False),
        sa.Column("original", sa.LargeBinary))
    op.create_table("ttcs_work_units",
        sa.Column("task_id", sa.Text, primary_key=True),
        sa.Column("unit_id", sa.Text, primary_key=True),
        sa.Column("branch_id", sa.Text, nullable=False),
        sa.Column("stage", sa.Text, nullable=False),
        sa.Column("level", sa.Integer, nullable=False),
        sa.Column("position", sa.Integer, nullable=False),
        sa.Column("inputs", sa.Text, nullable=False),
        sa.Column("dependencies", sa.Text, nullable=False),
        sa.Column("state", sa.Text, nullable=False, server_default="planned"),
        sa.Column("measurement", sa.Text, nullable=False, server_default="{}"))
    op.create_index("ttcs_work_branch", "ttcs_work_units", ["task_id", "branch_id", "level", "position"])


def downgrade():
    raise RuntimeError("Frozen materials and completed TTCS work must be retained")
