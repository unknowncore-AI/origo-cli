import tempfile
import unittest
from contextlib import closing
from pathlib import Path

from aros_extensions import ExtensionStore, PackageError
from aros_extensions.sources import ExtensionSources


class SourceSearchTests(unittest.TestCase):
    def test_bad_filters_do_not_hide_an_installed_skill(self):
        with tempfile.TemporaryDirectory() as root, closing(ExtensionStore(Path(root) / "store")) as store:
            for name in ("unit-fit", "unit-plot"):
                skill = store.working_root / name
                skill.mkdir()
                (skill / "SKILL.md").write_text("Work with a spectrum.")
                store.install(skill, kind="skill", name=name, operation_id=name)
            sources = ExtensionSources(store)
            page = sources.search(source_id="installed", environment=False, limit=1)
            self.assertEqual([item["name"] for item in page["items"]], ["unit-fit"])
            more = sources.search(source_id="installed", environment=False, cursor=page["next_cursor"])
            self.assertEqual([item["name"] for item in more["items"]], ["unit-plot"])
            self.assertIsNone(more.get("next_cursor"))
            self.assertEqual(sources.search(source_id="installed", query="absent")["items"], [])
            for field, value in (("kind", []), ("limit", True), ("environment", "false"),
                                 ("source_id", ""), ("cursor", []), ("query", 42)):
                with self.subTest(field=field), self.assertRaisesRegex(PackageError, field):
                    sources.search(**{"source_id": "installed", field: value})
