"""Native library import command/item receipts; adopt existing local records."""
from alembic import op
import sqlalchemy as sa

revision = "libraries_0001"
down_revision = "storage_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    metadata = sa.MetaData()

    def order_column():
        return [sa.Column("rowid", sa.BigInteger(), sa.Identity(), nullable=False, unique=True)] \
            if bind.dialect.name == "postgresql" else []

    sa.Table("library_imports", metadata,
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("request", sa.Text(), nullable=False),
        sa.Column("result", sa.Text()), *order_column())
    sa.Table("library_import_items", metadata,
        sa.Column("import_id", sa.Text(), sa.ForeignKey("library_imports.id"), primary_key=True),
        sa.Column("name", sa.Text(), primary_key=True),
        sa.Column("result", sa.Text(), nullable=False), *order_column())
    metadata.create_all(bind, checkfirst=True)


def downgrade():
    raise NotImplementedError("Library import receipts are retained; use a versioned restore")
