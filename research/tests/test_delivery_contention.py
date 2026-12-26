from pathlib import Path
import sqlite3
import tempfile
import unittest

from aros_research.database import connect


class DeliveryTests(unittest.TestCase):
    def test_contention_preserves_retry_identity_and_later_errors_remain_visible(self):
        from unittest.mock import patch
        from aros_research.core.service import ResearchService
        from aros_research.core.dispatch import admit_step, dispatch

        with tempfile.TemporaryDirectory() as root:
            db = connect(Path(root) / "research.sqlite")
            try:
                service = ResearchService(db, None)
                sid = service.create_session(goal="Compare two samples.", scope={"user_id": "u", "workspace_id": "w"},
                    workspace_root=root, model={"model": "fixture"}, sync_instruction_files=False)["id"]
                service.start_loop(sid, include_snapshot=False)
                run = admit_step(service, sid, execution_allowed=True)
                def command():
                    return service.store.one("SELECT command_id, state, error FROM research_outbox "
                                             "WHERE run_id=:run AND operation='create'", {"run": run})
                initial = command()
                self.assertEqual(initial["state"], "pending")
                locked = sqlite3.OperationalError("contention")
                locked.sqlite_errorcode = sqlite3.SQLITE_BUSY
                with patch("aros_research.core.dispatch._dispatch_command",
                           side_effect=[locked, ValueError("invalid request")]) as deliver:
                    params = {"command_ids": [initial["command_id"]]}
                    self.assertEqual(dispatch(service, sid, **params), {run})
                    self.assertEqual(command(), initial)
                    dispatch(service, sid, **params)
                    self.assertEqual([call.args[1]["command_id"] for call in deliver.call_args_list],
                                     [initial["command_id"]] * 2)
                    self.assertIn("invalid request", command()["error"])
            finally:
                db.close()
