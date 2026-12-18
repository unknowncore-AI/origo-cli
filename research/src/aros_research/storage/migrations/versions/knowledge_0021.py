"""Current vector views share retained historical shards until sources change."""
import json

from alembic import op
import sqlalchemy as sa

revision = "knowledge_0021"
down_revision = "knowledge_0020"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("knowledge_semantic_shards", sa.Column("current_path", sa.Text()))
    op.add_column("knowledge_semantic_shards", sa.Column("current_count", sa.Integer()))
    op.add_column("knowledge_semantic_shards", sa.Column("needs_refresh", sa.Integer(), nullable=False, server_default="0"))
    op.add_column("knowledge_semantic_fragments", sa.Column("source_key", sa.Text()))
    op.add_column("knowledge_semantic_fragments", sa.Column("object_key", sa.Text()))
    connection, after = op.get_bind(), 0
    while True:
        rows = connection.execute(sa.text("SELECT id,ref_json,object_ref_json FROM knowledge_semantic_fragments WHERE id>:after ORDER BY id LIMIT 1000"), {"after": after}).mappings().all()
        if not rows:
            break
        values = []
        for row in rows:
            keys = [json.loads(row[name]) for name in ("ref_json", "object_ref_json")]
            values.append({"id": row["id"], **{name: json.dumps([ref["origin"], ref["object_id"]], ensure_ascii=False, separators=(",", ":")) for name, ref in zip(("source", "object"), keys)}})
        connection.execute(sa.text("UPDATE knowledge_semantic_fragments SET source_key=:source,object_key=:object WHERE id=:id"), values)
        after = rows[-1]["id"]
    op.create_index("knowledge_semantic_source", "knowledge_semantic_fragments", ["index_key", "source_key"])
    op.create_index("knowledge_semantic_object", "knowledge_semantic_fragments", ["index_key", "object_key"])
    connection.execute(sa.text("UPDATE knowledge_semantic_shards SET needs_refresh=1"))


def downgrade():
    raise NotImplementedError("Retain derived current and historical vector views")
