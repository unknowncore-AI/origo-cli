"""Request-bound material evidence and durable gap-search intents."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0003"
down_revision = "knowledge_0002"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_tasks", sa.Column("coverage_json", sa.Text()))
    order = ([sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)]
             if op.get_bind().dialect.name == "postgresql" else [])
    op.create_table("knowledge_coverages",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("operation_id", sa.Text(), nullable=False),
        sa.Column("task_id", sa.Text()),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("revision", sa.Integer(), nullable=False, server_default="0"),
        sa.Column("record_json", sa.Text(), nullable=False), *order,
        sa.UniqueConstraint("scope_json", "task_id"))
    op.create_table("knowledge_coverage_commands",
        sa.Column("coverage_key", sa.Text(), sa.ForeignKey("knowledge_coverages.key"), primary_key=True),
        sa.Column("command_id", sa.Text(), primary_key=True),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("result_json", sa.Text(), nullable=False))
    op.create_table("knowledge_gap_searches",
        sa.Column("search_key", sa.Text(), sa.ForeignKey("knowledge_searches.key"), primary_key=True),
        sa.Column("coverage_key", sa.Text(), sa.ForeignKey("knowledge_coverages.key"), nullable=False),
        sa.Column("operation_id", sa.Text(), nullable=False),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("gaps_json", sa.Text(), nullable=False),
        sa.Column("coverage_revision", sa.Integer(), nullable=False))
    op.create_index("knowledge_gap_search_coverage", "knowledge_gap_searches", ["coverage_key"])


def downgrade():
    raise NotImplementedError("Retain request evidence and search history; restore a versioned database instead")
