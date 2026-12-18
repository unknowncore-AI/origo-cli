"""Incremental material handoff and organization ownership within one import."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0016"
down_revision = "knowledge_0015"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_acquisition_items", sa.Column("interpretation_ready", sa.Integer(),
                                                          nullable=False, server_default="0"))
    op.execute(sa.text("""UPDATE knowledge_acquisition_items SET interpretation_ready=1
        WHERE task_key IN (SELECT key FROM knowledge_acquisitions WHERE interpretation_ready=1)"""))
    op.create_index("knowledge_acquisition_handoff", "knowledge_acquisition_items",
                    ["task_key", "interpretation_ready", "done", "ordinal"])
    op.create_table("knowledge_organization_items",
        sa.Column("task_key", sa.Text(), sa.ForeignKey("knowledge_user_tasks.key"), primary_key=True),
        sa.Column("ordinal", sa.Integer(), primary_key=True),
        sa.Column("child_task_id", sa.Text()),
        sa.Column("source_json", sa.Text(), nullable=False),
        sa.Column("contribution_json", sa.Text()))
    op.create_index("knowledge_organization_children", "knowledge_organization_items",
                    ["task_key", "child_task_id", "ordinal"])


def downgrade():
    raise NotImplementedError("Retain imported material handoff and organization contributions")
