from alembic import op
import sqlalchemy as sa

revision = "research_0037"
down_revision = "research_0036"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_runs", sa.Column("trace_spec", sa.Text(), nullable=True))
    op.add_column("research_runs", sa.Column("trace_snapshot", sa.Text(), nullable=True))
    op.add_column("research_run_contexts", sa.Column("trace_checkpoint", sa.Text(), nullable=True))
    missing_run = sa.text("trace_spec IS NULL OR trace_snapshot IS NULL")
    missing_context = sa.text("trace_checkpoint IS NULL")
    op.create_index("research_runs_trace_pending", "research_runs", ["created_at", "id"],
                    sqlite_where=missing_run, postgresql_where=missing_run)
    op.create_index("research_contexts_trace_pending", "research_run_contexts", ["run_id"],
                    sqlite_where=missing_context, postgresql_where=missing_context)


def downgrade():
    raise NotImplementedError("Research records are retained")
