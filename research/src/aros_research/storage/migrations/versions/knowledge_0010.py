"""User-owned Knowledge configuration, commands and durable task admission."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0010"
down_revision = "knowledge_0009"
branch_labels = None
depends_on = None


def upgrade():
    op.create_table("knowledge_user_config",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("revision", sa.BigInteger(), nullable=False),
        sa.Column("config_json", sa.Text(), nullable=False),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False))
    op.create_table("knowledge_user_commands",
        sa.Column("key", sa.Text(), primary_key=True),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("operation", sa.Text(), nullable=False),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("result_json", sa.Text()))

    # SQLite requires its generated integer sequence to be the physical PK.
    sqlite = op.get_bind().dialect.name == "sqlite"
    op.create_table("knowledge_user_tasks",
        sa.Column("key", sa.Text(), primary_key=not sqlite, nullable=False, unique=sqlite),
        sa.Column("sequence", sa.Integer().with_variant(sa.BigInteger(), "postgresql"),
                  sa.Identity(), primary_key=sqlite, nullable=False, unique=not sqlite),
        sa.Column("operation_id", sa.Text(), nullable=False),
        sa.Column("scope_json", sa.Text(), nullable=False),
        sa.Column("kind", sa.Text(), nullable=False),
        sa.Column("request_json", sa.Text(), nullable=False),
        sa.Column("status", sa.Text(), nullable=False),
        sa.Column("spec_json", sa.Text()),
        sa.Column("configuration_revision", sa.BigInteger()),
        sa.Column("result_json", sa.Text()),
        sa.Column("error_json", sa.Text()),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("updated_at", sa.Text(), nullable=False),
        sqlite_autoincrement=True)
    op.create_index("knowledge_user_tasks_status_sequence", "knowledge_user_tasks", ["status", "sequence"])


def downgrade():
    raise NotImplementedError("Retain Knowledge configuration receipts and pending user tasks")
