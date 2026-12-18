"""Pin filtered vector views to the catalog cut used to construct them."""
from alembic import op
import sqlalchemy as sa

revision = "knowledge_0023"
down_revision = "knowledge_0022"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_semantic_shards", sa.Column("current_cut", sa.BigInteger()))
    # Old vectors remain reusable. Recompute only filtered views, one shard per
    # existing worker pass, before serving them as a version-qualified shortcut.
    op.get_bind().execute(sa.text("UPDATE knowledge_semantic_shards SET needs_refresh=1 WHERE current_path IS NOT NULL"))


def downgrade():
    raise NotImplementedError("Retain the source cut of derived vector views")
