"""Memory progress and per-human Copilot work, outside the research control loop."""
from alembic import op
import sqlalchemy as sa

revision = "research_0024"
down_revision = "research_0023"
branch_labels = None
depends_on = None


def upgrade():
    op.execute("UPDATE research_step_explanation_config SET enabled=0 WHERE revision=0")
    seq = sa.BigInteger().with_variant(sa.Integer(), "sqlite")
    op.create_table("research_observer_runs",
        sa.Column("run_id", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("role", sa.Text(), nullable=False),
        sa.Column("owner_id", sa.Text(), nullable=False),
        sa.Column("spec", sa.Text(), nullable=False),
        sa.Column("status", sa.Text(), nullable=False, server_default="pending_create"),
        sa.Column("snapshot", sa.Text()),
        sa.Column("usage", sa.Text()),
        sa.Column("checkpoint", sa.Text(), nullable=False, server_default="{}"),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("finished_at", sa.Text()))
    op.create_index("research_observer_runs_open", "research_observer_runs", ["status", "created_at"])
    op.create_index("research_observer_runs_session", "research_observer_runs", ["session_id", "role", "created_at"])
    op.create_table("research_progress_state",
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), primary_key=True),
        sa.Column("scanned_event", sa.BigInteger(), nullable=False, server_default="0"),
        sa.Column("native_cursor", sa.Text(), nullable=False, server_default="{}"),
        sa.Column("pending_sources", sa.Text(), nullable=False, server_default="[]"),
        sa.Column("pending_since", sa.Text()),
        sa.Column("latest_at", sa.Text()),
        sa.Column("revision", sa.Integer(), nullable=False, server_default="0"),
        sa.Column("published_job_id", sa.Text()),
        sa.Column("active_job_id", sa.Text()))
    op.create_table("research_progress_jobs",
        sa.Column("id", sa.Text(), primary_key=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("base_revision", sa.Integer(), nullable=False),
        sa.Column("run_id", sa.Text(), sa.ForeignKey("research_observer_runs.run_id"), nullable=False, unique=True),
        sa.Column("from_event", sa.BigInteger(), nullable=False),
        sa.Column("through_event", sa.BigInteger(), nullable=False),
        sa.Column("request", sa.Text(), nullable=False),
        sa.Column("state", sa.Text(), nullable=False),
        sa.Column("landscape", sa.Text()),
        sa.Column("error", sa.Text()),
        sa.Column("created_at", sa.Text(), nullable=False),
        sa.Column("finished_at", sa.Text()))
    op.create_index("research_progress_jobs_session", "research_progress_jobs", ["session_id", "state"])
    # Adoption starts at the saved history boundary; upgrading does not charge
    # users for automatically reinterpreting all their historical Sessions.
    op.execute("""INSERT INTO research_progress_state(session_id, scanned_event)
        SELECT s.id, COALESCE(MAX(e.seq),0) FROM research_sessions s
        LEFT JOIN research_events e ON e.session_id=s.id GROUP BY s.id""")
    op.create_table("research_observer_copilot_messages",
        sa.Column("seq", seq, sa.Identity(), primary_key=True),
        sa.Column("id", sa.Text(), nullable=False, unique=True),
        sa.Column("session_id", sa.Text(), sa.ForeignKey("research_sessions.id"), nullable=False),
        sa.Column("human_user_id", sa.Text()),
        sa.Column("actor", sa.Text(), nullable=False),
        sa.Column("content", sa.Text(), nullable=False),
        sa.Column("refs", sa.Text(), nullable=False, server_default="[]"),
        sa.Column("question_id", sa.Text()),
        sa.Column("source", sa.Text()),
        sa.Column("input_message_count", sa.Integer()),
        sa.Column("input_context_version", sa.Integer()),
        sa.Column("run_id", sa.Text(), sa.ForeignKey("research_observer_runs.run_id")),
        sa.Column("state", sa.Text(), nullable=False),
        sa.Column("error", sa.Text()),
        sa.Column("command_id", sa.Text(), unique=True),
        sa.Column("created_at", sa.Text(), nullable=False))
    op.create_index("research_observer_copilot_session", "research_observer_copilot_messages",
                    ["session_id", "human_user_id", "seq"])


def downgrade():
    raise NotImplementedError("Progress and Copilot conversations are retained with their Sessions")
