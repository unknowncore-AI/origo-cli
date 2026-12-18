import json

from alembic import op
import sqlalchemy as sa

from aros_research.ttcs.run_projection import control_projection, pending_projection
from aros_research.storage.control_data import AUXILIARY_RUNS, finish_control_data

revision = "auxiliary_0002"
down_revision = "auxiliary_0001"
branch_labels = None
depends_on = None


def upgrade():
    bind = op.get_bind()
    op.drop_index("auxiliary_runs_pending", table_name="auxiliary_runs")
    if bind.dialect.name == "postgresql":
        finish_control_data(bind, AUXILIARY_RUNS)
    else:
        op.add_column("auxiliary_runs", sa.Column("control_data", sa.Text(), nullable=False, server_default="{}"))
        after = 0
        while True:
            rows = bind.execute(sa.text("""SELECT rowid,spec,snapshot,observations FROM auxiliary_runs
                WHERE rowid>:after ORDER BY rowid LIMIT 128"""), {"after": after}).mappings().all()
            if not rows:
                break
            for row in rows:
                value = control_projection(json.loads(row["spec"]),
                    json.loads(row["snapshot"]) if row["snapshot"] else None,
                    json.loads(row["observations"]))
                bind.execute(sa.text("UPDATE auxiliary_runs SET control_data=:value WHERE rowid=:rowid"),
                    {"value": json.dumps(value, ensure_ascii=True, separators=(",", ":")), "rowid": row["rowid"]})
            after = rows[-1]["rowid"]
    op.create_index("auxiliary_runs_pending", "auxiliary_runs", ["owner"],
        sqlite_where=sa.text(pending_projection("sqlite")),
        postgresql_where=sa.text(pending_projection("postgresql")))


def downgrade():
    raise NotImplementedError("Auxiliary research history is retained")
