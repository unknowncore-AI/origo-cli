"""Version-bound multi-material synthesis on the shared auxiliary Run outbox."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0008"
down_revision = "knowledge_0007"
branch_labels = None
depends_on = "auxiliary_0001"


def upgrade():
    order = ([sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)]
             if op.get_bind().dialect.name == "postgresql" else [])
    op.create_table("knowledge_syntheses",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("operation_id", sa.Text(), nullable=False),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("cache_key", sa.Text(), nullable=False),
        sa.Column("status", sa.Text(), nullable=False, server_default="pending"),
        sa.Column("phase", sa.Text(), nullable=False, server_default="sources"),
        sa.Column("manifest_json", sa.Text()),
        sa.Column("result_json", sa.Text()), *order)
    op.create_index("knowledge_syntheses_pending", "knowledge_syntheses", ["status"])
    op.create_index("knowledge_syntheses_reuse", "knowledge_syntheses", ["cache_key"])
    op.create_table("knowledge_synthesis_stages",
        sa.Column("task_key", sa.Text(), sa.ForeignKey("knowledge_syntheses.key"), primary_key=True),
        sa.Column("stage_id", sa.Text(), primary_key=True),
        sa.Column("level", sa.Integer(), nullable=False),
        sa.Column("position", sa.Integer(), nullable=False),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("inputs_json", sa.Text(), nullable=False),
        sa.Column("cache_key", sa.Text(), nullable=False),
        sa.Column("run_id", sa.Text()),
        sa.Column("output_json", sa.Text()),
        sa.Column("output_ref_json", sa.Text()),
        sa.Column("source_run_ids_json", sa.Text(), nullable=False, server_default="[]"),
        sa.Column("error_json", sa.Text()))
    op.create_index("knowledge_synthesis_stage_reuse", "knowledge_synthesis_stages", ["cache_key"])


def downgrade():
    raise NotImplementedError("Keep synthesis sources, completed stages and native receipts")
