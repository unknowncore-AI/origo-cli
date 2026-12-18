"""Default explanations begin after retained committed Steps, not historical backfill."""
from datetime import datetime, timezone

from alembic import op
import sqlalchemy as sa

revision = "research_0023"
down_revision = "research_0022"
branch_labels = None
depends_on = None


def upgrade():
    op.add_column("research_step_explanation_config",
                  sa.Column("after_step_ordinal", sa.Integer(), nullable=False, server_default="0"))
    bind = op.get_bind()
    # Explicit configurations keep their original languages, enabled value,
    # revision and historical coverage. Only previously unconfigured Sessions
    # adopt the default, excluding work already committed at upgrade time.
    adopted = bind.execute(sa.text("""INSERT INTO research_step_explanation_config
        (session_id,revision,enabled,updated_at,after_step_ordinal)
        SELECT s.id,0,1,:updated,COALESCE(MAX(t.ordinal),0)
        FROM research_sessions s
        LEFT JOIN research_steps t ON t.session_id=s.id AND t.status='committed'
        WHERE NOT EXISTS(SELECT 1 FROM research_step_explanation_config c WHERE c.session_id=s.id)
        GROUP BY s.id RETURNING session_id"""), {"updated": datetime.now(timezone.utc).isoformat()})
    sessions = [{"session": row[0]} for row in adopted]
    if sessions:
        bind.execute(sa.text("""INSERT INTO research_step_explanation_languages(session_id,language)
            VALUES(:session,'auto')"""), sessions)


def downgrade():
    raise NotImplementedError("Retain explanation preferences and historical adoption boundaries")
