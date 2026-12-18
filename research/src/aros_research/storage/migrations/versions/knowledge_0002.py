"""Version-pinned material overviews and resumable native Run stages."""

from alembic import op
import sqlalchemy as sa


revision = "knowledge_0002"
down_revision = "knowledge_0001"
branch_labels = None
depends_on = None


def upgrade():
    order = ([sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)]
             if op.get_bind().dialect.name == "postgresql" else [])
    op.create_table("knowledge_overviews",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("operation_id", sa.Text(), nullable=False),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("status", sa.Text(), nullable=False, server_default="pending"),
        sa.Column("manifest_json", sa.Text()), sa.Column("result_json", sa.Text()), *order)
    op.create_index("knowledge_overviews_pending", "knowledge_overviews", ["status"])
    op.create_table("knowledge_overview_stages",
        sa.Column("task_key", sa.Text(), sa.ForeignKey("knowledge_overviews.key"), primary_key=True),
        sa.Column("stage_id", sa.Text(), primary_key=True),
        sa.Column("level", sa.Integer(), nullable=False),
        sa.Column("position", sa.Integer(), nullable=False),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("inputs_json", sa.Text(), nullable=False),
        sa.Column("cache_key", sa.Text(), nullable=False),
        sa.Column("execution_key", sa.Text()),
        sa.Column("run_task_id", sa.Text()), sa.Column("spec_json", sa.Text()),
        sa.Column("output_json", sa.Text()), sa.Column("error_json", sa.Text()))
    op.create_index("knowledge_overview_stage_reuse", "knowledge_overview_stages", ["cache_key", "execution_key"])
    op.create_table("knowledge_overview_cache",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("output_json", sa.Text(), nullable=False))
    op.create_table("knowledge_overview_publications",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("source_key", sa.Text(), nullable=False),
        sa.Column("material_key", sa.Text(), nullable=False),
        sa.Column("representation_key", sa.Text(), nullable=False),
        sa.Column("context_key", sa.Text(), nullable=False),
        sa.Column("detail", sa.Text(), nullable=False),
        sa.Column("result_json", sa.Text(), nullable=False))
    op.create_index("knowledge_overview_sources", "knowledge_overview_publications", ["scope_json", "source_key"])
    op.create_index("knowledge_overview_materials", "knowledge_overview_publications", ["scope_json", "material_key"])
    op.create_index("knowledge_overview_texts", "knowledge_overview_publications", ["scope_json", "representation_key"])


def downgrade():
    raise NotImplementedError("Retain source provenance and completed work; restore a versioned database instead")
