"""Step explanations authored together by one Progress batch, retaining old jobs."""
from alembic import op
import sqlalchemy as sa

revision = "research_0026"
down_revision = "research_0025"
branch_labels = None
depends_on = None
sqlite_rebuild_tables = True


def upgrade():
    with op.batch_alter_table("research_step_explanation_jobs") as batch:
        batch.alter_column("run_id", existing_type=sa.Text(), nullable=True)
        batch.add_column(sa.Column("progress_job_id", sa.Text(), nullable=True))
        batch.create_foreign_key("research_step_explanation_progress_job_fk", "research_progress_jobs",
                                 ["progress_job_id"], ["id"])
    op.create_index("research_step_explanation_progress_job", "research_step_explanation_jobs", ["progress_job_id"])
    op.execute("UPDATE research_step_explanation_config SET enabled=1 WHERE revision=0")


def downgrade():
    raise NotImplementedError("Retain Progress-authored explanations and original independent Runs")
