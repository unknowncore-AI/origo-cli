import json

from alembic import op
import sqlalchemy as sa

from aros_research.run_projection import spec_control_projection, snapshot_control_projection
from aros_research.storage.control_data import RESEARCH_RUNS, finish_control_data

revision = "research_0039"
down_revision = "research_0038"
branch_labels = None
depends_on = None


def upgrade():
    connection = op.get_bind()
    if connection.dialect.name == "postgresql":
        finish_control_data(connection, RESEARCH_RUNS)
        return
    op.add_column("research_runs", sa.Column("control_data", sa.Text(), nullable=False, server_default="{}"))
    after = ""
    while True:
        rows = connection.execute(sa.text("""SELECT id,spec,snapshot FROM research_runs
            WHERE id>:after ORDER BY id LIMIT 32"""), {"after": after}).mappings().all()
        if not rows:
            return
        for row in rows:
            control = {
                "spec": spec_control_projection(json.loads(row["spec"])),
                "snapshot": snapshot_control_projection(json.loads(row["snapshot"]) if row["snapshot"] else None),
            }
            connection.execute(sa.text("UPDATE research_runs SET control_data=:control WHERE id=:id"),
                {"id": row["id"], "control": json.dumps(control, ensure_ascii=True, separators=(",", ":"))})
        after = rows[-1]["id"]


def downgrade():
    op.drop_column("research_runs", "control_data")
