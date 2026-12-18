"""Keep the original Session budget owner when its current project changes."""
from alembic import op
import sqlalchemy as sa

revision = "research_0012"
down_revision = "research_0011"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_budget_groups", sa.Column("owner_scope", sa.Text(), nullable=False, server_default="{}"))
    op.execute(sa.text("""UPDATE research_budget_groups SET owner_scope=(
        SELECT scope FROM research_sessions WHERE research_sessions.id=research_budget_groups.session_id),
        revision=revision+1"""))


def downgrade():
    raise NotImplementedError("Budget ownership and accumulated usage must remain available")
