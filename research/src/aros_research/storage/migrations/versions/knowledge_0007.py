"""Order completed overview receipts without reordering open Knowledge maps."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0007"
down_revision = "knowledge_0006"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_overviews", sa.Column("completion_seq", sa.BigInteger()))
    # Historical completion times were not recorded. Preserve their existing
    # receipt order; pending requests get their sequence only when completed.
    version = ("CAST(result_json AS jsonb) #>> '{overview_ref,version_id}'"
               if op.get_bind().dialect.name == "postgresql"
               else "json_extract(result_json,'$.overview_ref.version_id')")
    op.execute(sa.text(f"""UPDATE knowledge_overviews SET completion_seq=rowid
        WHERE status IN ('ready','partial') AND {version} IS NOT NULL"""))
    op.create_index("knowledge_overviews_completion", "knowledge_overviews", ["completion_seq"], unique=True)


def downgrade():
    raise NotImplementedError("Retain completed overview order and Knowledge map cursors")
