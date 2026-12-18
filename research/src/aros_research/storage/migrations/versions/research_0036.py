from alembic import op
import sqlalchemy as sa

revision = "research_0036"
down_revision = "research_0035"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("research_user_models",
        sa.Column("user_id", sa.Text(), primary_key=True),
        sa.Column("revision", sa.Integer(), nullable=False),
        sa.Column("config", sa.Text(), nullable=False))


def downgrade():
    raise NotImplementedError("User model choices are retained")
