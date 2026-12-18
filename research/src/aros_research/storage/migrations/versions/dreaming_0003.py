"""Readable user/project memory publications with stable human-named locations."""
from alembic import op
import sqlalchemy as sa


revision = "dreaming_0003"
down_revision = "dreaming_0002"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("dreaming_file_roots",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope", sa.Text(), nullable=False),
        sa.Column("workspace_root", sa.Text(), nullable=False),
        sa.Column("directory", sa.Text(), nullable=False),
        sa.Column("path_key", sa.Text(), nullable=False, unique=True))
    op.add_column("dreaming_jobs", sa.Column("publication_files", sa.Text()))


def downgrade():
    raise NotImplementedError("Keep published memory locations and source references")
