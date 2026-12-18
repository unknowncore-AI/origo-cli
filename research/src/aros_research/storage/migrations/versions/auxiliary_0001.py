"""Durable auxiliary Run associations and command outbox."""

from alembic import op
import sqlalchemy as sa

from aros_research.storage.sql import pending_run


revision = "auxiliary_0001"
down_revision = "storage_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    existing = set(sa.inspect(bind).get_table_names())
    if "auxiliary_runs" not in existing:
        rowid = [sa.Column("rowid", sa.BigInteger(), sa.Identity(), unique=True)] if bind.dialect.name == "postgresql" else []
        op.create_table(
            "auxiliary_runs",
            sa.Column("owner", sa.Text(), primary_key=True),
            sa.Column("branch_id", sa.Text(), primary_key=True),
            sa.Column("run_id", sa.Text(), nullable=False, unique=True),
            sa.Column("spec", sa.Text(), nullable=False),
            sa.Column("snapshot", sa.Text()),
            sa.Column("cursor", sa.BigInteger(), nullable=False, server_default="0"),
            sa.Column("observations", sa.Text(), nullable=False, server_default='{"tools":{},"usage":{}}'),
            *rowid,
        )
    if "auxiliary_commands" not in existing:
        op.create_table(
            "auxiliary_commands",
            sa.Column("ordinal", sa.Integer().with_variant(sa.BigInteger(), "postgresql"), sa.Identity(), primary_key=True),
            sa.Column("command_id", sa.Text(), nullable=False, unique=True),
            sa.Column("owner", sa.Text(), nullable=False),
            sa.Column("branch_id", sa.Text(), nullable=False),
            sa.Column("operation", sa.Text(), nullable=False),
            sa.Column("payload", sa.Text(), nullable=False),
            sa.Column("delivered", sa.Integer(), nullable=False, server_default="0"),
            sqlite_autoincrement=True,
        )
    indexes = {item["name"] for table in ("auxiliary_runs", "auxiliary_commands")
               for item in sa.inspect(bind).get_indexes(table)}
    if "auxiliary_runs_pending" not in indexes:
        op.create_index("auxiliary_runs_pending", "auxiliary_runs", ["owner"],
                        sqlite_where=sa.text(pending_run("sqlite")),
                        postgresql_where=sa.text(pending_run("postgresql")))
    if "auxiliary_commands_pending" not in indexes:
        op.create_index("auxiliary_commands_pending", "auxiliary_commands", ["owner", "ordinal"],
                        sqlite_where=sa.text("delivered=0"), postgresql_where=sa.text("delivered=0"))


def downgrade():
    raise NotImplementedError("Auxiliary research history is retained; use a versioned database restore")
