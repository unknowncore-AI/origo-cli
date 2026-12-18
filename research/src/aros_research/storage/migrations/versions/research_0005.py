"""Frozen dialogue/Mind sources and their publication receipts, independent of Steps."""
from alembic import op
import sqlalchemy as sa

revision = "research_0005"
down_revision = "research_0004"
branch_labels = None
depends_on = None


def upgrade():
    number = sa.BigInteger().with_variant(sa.Integer, "sqlite")
    op.create_table("research_dialogue_cursors",
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), primary_key=True),
        sa.Column("message_seq", number, nullable=False, server_default="0"),
        sa.Column("mind_revision", number, nullable=False, server_default="0"),
        sa.Column("event_seq", number, nullable=False, server_default="0"))
    op.create_table("research_dialogue_captures",
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("after_message", number, nullable=False),
        sa.Column("through_message", number, nullable=False),
        sa.Column("after_mind", number, nullable=False),
        sa.Column("through_mind", number, nullable=False),
        sa.Column("through_event", number, nullable=False),
        sa.Column("payload", sa.Text(), nullable=False),
        sa.Column("source_cut", sa.Text()),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("published_at", sa.Text()))
    op.create_index("research_dialogue_pending", "research_dialogue_captures", ["session_id"], unique=True,
        sqlite_where=sa.text("source_cut IS NULL"), postgresql_where=sa.text("source_cut IS NULL"))
    op.create_index("research_dialogue_history", "research_dialogue_captures", ["session_id", "through_event"])
    op.create_index("research_messages_session_seq", "research_messages", ["session_id", "seq"])
    # Source associations must not rescan a Session's full event history per batch.
    postgres = op.get_bind().dialect.name == "postgresql"
    for field in ("message_id", "run_id"):
        expression = (f"(CAST(data AS jsonb) #>> '{{{field}}}')" if postgres
                      else f"CAST(json_extract(data,'$.{field}') AS TEXT)")
        op.create_index("research_events_" + field, "research_events", ["session_id", sa.text(expression)])


def downgrade():
    raise NotImplementedError("Frozen dialogue sources and publication receipts are retained")
