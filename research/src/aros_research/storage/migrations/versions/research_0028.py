"""Spectrum revisions for initial preparation and ongoing Core/Spirit Steps."""
from alembic import op
import sqlalchemy as sa

revision = "research_0028"
down_revision = "research_0027"
branch_labels = None
depends_on = None
sqlite_rebuild_tables = True


def upgrade():
    sources = "research_step_explanation_sources"
    convention = {"uq": "uq_%(table_name)s_%(column_0_name)s"}
    constraints = sa.inspect(op.get_bind()).get_unique_constraints(sources)
    old = next(item for item in constraints
               if item["column_names"] == ["step_id", "source_run_id", "committed_at"])
    with op.batch_alter_table(sources, naming_convention=convention) as batch:
        batch.drop_constraint(old["name"] or "uq_research_step_explanation_sources_step_id", type_="unique")
        batch.alter_column("step_id", existing_type=sa.Text(), nullable=True)
        batch.add_column(sa.Column("source_event", sa.Integer(), nullable=False, server_default="0"))
    with op.batch_alter_table("research_step_explanation_jobs") as batch:
        batch.alter_column("step_id", existing_type=sa.Text(), nullable=True)
        batch.create_unique_constraint("research_explanation_source_language", ["source_version", "language"])
    op.create_index("research_explanation_source_order", sources,
                    ["session_id", "step_id", "source_event", "created_at"])


def downgrade():
    raise NotImplementedError("Retain initial and ongoing Spirit explanation history")
