from alembic import op
import sqlalchemy as sa

revision = "research_0041"
down_revision = "research_0040"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_steps", sa.Column("trace_record", sa.Text(), nullable=True))
    pending = sa.text("status='committed' AND trace_record IS NULL")
    op.create_index("research_steps_trace_pending", "research_steps", ["run_id"],
                    sqlite_where=pending, postgresql_where=pending)


def downgrade():
    op.drop_index("research_steps_trace_pending", table_name="research_steps")
    op.drop_column("research_steps", "trace_record")
