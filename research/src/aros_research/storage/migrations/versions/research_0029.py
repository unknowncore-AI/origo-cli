"""Retain multiple Spectrum attempts for the same frozen source and language."""
from alembic import op
import sqlalchemy as sa

revision = "research_0029"
down_revision = "research_0028"
branch_labels = None
depends_on = None
sqlite_rebuild_tables = True


def upgrade():
    jobs = "research_step_explanation_jobs"
    convention = {"uq": "uq_%(table_name)s_%(column_0_name)s"}
    constraints = sa.inspect(op.get_bind()).get_unique_constraints(jobs)
    with op.batch_alter_table(jobs, naming_convention=convention) as batch:
        for columns in (["step_id", "language", "source_version"], ["source_version", "language"]):
            old = next(item for item in constraints if item["column_names"] == columns)
            batch.drop_constraint(old["name"] or f"uq_{jobs}_{columns[0]}", type_="unique")
    op.create_index("research_explanation_source_language", jobs, ["source_version", "language"])


def downgrade():
    raise NotImplementedError("Retain Spectrum attempts, original narratives and frozen sources")
