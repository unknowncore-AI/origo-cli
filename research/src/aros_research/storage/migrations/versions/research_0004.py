"""Human notification projections and durable channel delivery receipts."""
from alembic import op
import sqlalchemy as sa

revision = "research_0004"
down_revision = "research_0003"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    metadata = sa.MetaData()
    number = sa.BigInteger().with_variant(sa.Integer, "sqlite")

    def text(name, nullable=False):
        return sa.Column(name, sa.Text, nullable=nullable)

    # These tables are in the Research database so cursor advancement and
    # notification/outbox creation commit together under the Session owner.
    notice = sa.Table("research_notifications", metadata,
        sa.Column("seq", number, sa.Identity(), primary_key=True),
        text("id"), text("recipient_user_id"), text("scope"), text("session_id"), text("kind"),
        text("source_id"), sa.Column("source_event_seq", number, nullable=False),
        text("message_id", True), text("decision_id", True), text("actor"), text("title"), text("preview"),
        text("created_at"), text("read_at", True), text("resolved_at", True),
        sa.UniqueConstraint("id"), sa.UniqueConstraint("recipient_user_id", "kind", "source_id"),
        sqlite_autoincrement=True)
    sa.Index("research_notifications_inbox", notice.c.recipient_user_id, notice.c.seq)
    sa.Table("research_notification_cursors", metadata,
        text("recipient_user_id"), text("session_id"), sa.Column("event_seq", number, nullable=False),
        sa.PrimaryKeyConstraint("recipient_user_id", "session_id"))
    sa.Table("research_notification_channels", metadata,
        text("recipient_user_id"), text("id"), text("settings"),
        sa.Column("revision", number, nullable=False), text("created_at"), text("updated_at"),
        sa.PrimaryKeyConstraint("recipient_user_id", "id"))
    delivery = sa.Table("research_notification_deliveries", metadata,
        sa.Column("id", sa.Text, primary_key=True),
        sa.Column("notification_id", sa.Text, sa.ForeignKey("research_notifications.id"), nullable=False),
        text("recipient_user_id"), text("channel_id"), sa.Column("channel_revision", number, nullable=False),
        text("channel_settings"), text("state"), sa.Column("attempts", number, nullable=False),
        sa.Column("attempt_limit", number, nullable=False),
        text("next_attempt_at", True), text("started_at", True), text("delivered_at", True),
        text("last_error", True), text("claim", True), text("lease_until", True),
        sa.UniqueConstraint("notification_id", "channel_id"))
    sa.Index("research_notification_deliveries_due", delivery.c.recipient_user_id, delivery.c.state,
             delivery.c.next_attempt_at)
    metadata.create_all(bind, checkfirst=True)


def downgrade():
    raise NotImplementedError("Notification delivery receipts must be preserved")
