from alembic import op
import sqlalchemy as sa

revision = "research_0038"
down_revision = "research_0037"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_sessions", sa.Column("execution_target", sa.Text(), nullable=False, server_default="{}"))


def downgrade():
    raise NotImplementedError("Research records are retained")
