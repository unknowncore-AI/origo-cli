"""Keep Dreaming's embedded continuation schema at its current owner contract."""
revision = "dreaming_0002"
down_revision = ("dreaming_0001", "continuation_0002")
branch_labels = None
depends_on = None


def upgrade():
    pass


def downgrade():
    raise NotImplementedError("Dreaming continuation receipts are retained")
