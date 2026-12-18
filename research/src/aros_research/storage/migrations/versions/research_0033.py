"""Keep grouped human questions and answers on the existing decision owner."""
from alembic import op
import sqlalchemy as sa

revision = "research_0033"
down_revision = "research_0032"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_decisions", sa.Column("questions", sa.Text(), nullable=True))
    op.add_column("research_decisions", sa.Column("answers", sa.Text(), nullable=True))


def downgrade():
    raise NotImplementedError("Retain authored human questions and answers")
