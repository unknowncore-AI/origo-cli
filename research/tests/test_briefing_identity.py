import json
from pathlib import Path
import tempfile
import unittest

from aros_research.core.service import ResearchService
from aros_research.database import connect


class BriefingIdentityTests(unittest.TestCase):
    def setUp(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        self.service = ResearchService(db, None)
        self.request = dict(goal="Compare the samples.", command_id="compare", workspace_root=root.name,
                            scope={"user_id": "u", "workspace_id": "w"}, model={"model": "fixture"},
                            briefing_files=["a.csv", "raw/b.csv"], sync_instruction_files=False)
        self.digests = {"a.csv": "a" * 64, "raw/b.csv": "b" * 64}

    def create(self, **changes):
        return self.service.create_session(**{**self.request, **changes})

    def test_retry_requires_the_original_content_before_upload(self):
        created = self.create(briefing_sha256=self.digests)
        retry = self.create(briefing_sha256=dict(reversed(self.digests.items())))
        self.assertEqual(retry["id"], created["id"])
        for digest in self.digests.values():
            self.assertNotIn(digest, json.dumps(created))
        with self.assertRaisesRegex(ValueError, "Command identity"):
            self.create(briefing_sha256={**self.digests, "raw/b.csv": "c" * 64})
        with self.assertRaisesRegex(ValueError, "Command identity"):
            self.create()

    def test_legacy_retry_cannot_claim_new_digests(self):
        first = self.create()
        with self.assertRaisesRegex(ValueError, "Command identity"):
            self.create(briefing_sha256=self.digests)
        self.assertEqual(self.create()["id"], first["id"])

    def test_digests_must_cover_each_file_once(self):
        cases = [[], {"a.csv": "a" * 64}, {**self.digests, "extra": "a" * 64},
                 {"a.csv": "a" * 64, "b.csv": "b" * 64}]
        cases.extend({**self.digests, "a.csv": value} for value in (None, "a" * 63, "A" * 64, "g" * 64))
        for invalid in cases:
            with self.subTest(invalid=invalid), self.assertRaisesRegex(ValueError, "briefing_sha256"):
                self.create(briefing_sha256=invalid)
        with self.assertRaisesRegex(ValueError, "briefing_sha256"):
            self.create(briefing_files=["a.csv", "./a.csv"], briefing_sha256={"a.csv": "a" * 64})
        self.assertIsNone(self.service.store.one("SELECT id FROM research_sessions"))
