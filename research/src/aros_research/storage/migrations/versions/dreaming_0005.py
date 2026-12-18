revision = "dreaming_0005"
down_revision = "dreaming_0004"
branch_labels = None
depends_on = "auxiliary_0002"


def upgrade():
    pass


def downgrade():
    raise NotImplementedError("Auxiliary research history is retained")
