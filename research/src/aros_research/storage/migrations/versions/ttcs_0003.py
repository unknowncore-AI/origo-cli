revision = "ttcs_0003"
down_revision = "ttcs_0002"
branch_labels = None
depends_on = "auxiliary_0002"


def upgrade():
    pass


def downgrade():
    raise NotImplementedError("Auxiliary research history is retained")
