from alembic import op
import sqlalchemy as sa

revision = "knowledge_0036"
down_revision = "knowledge_0035"
branch_labels = None
depends_on = None


def upgrade():
    if op.get_bind().dialect.name == "postgresql":
        for table in ("knowledge_embedding_configuration", "knowledge_maintenance_scopes"):
            op.add_column(table, sa.Column("rowid", sa.BigInteger(), sa.Identity(), nullable=False))
            op.create_index(table + "_created", table, ["rowid"], unique=True)


def downgrade():
    if op.get_bind().dialect.name == "postgresql":
        for table in ("knowledge_embedding_configuration", "knowledge_maintenance_scopes"):
            op.drop_index(table + "_created", table_name=table)
            op.drop_column(table, "rowid")
