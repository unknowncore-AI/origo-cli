"""A continued Step may finish more than one Run in the same directory."""
import json
from contextlib import nullcontext
from unittest import TestCase
from unittest.mock import Mock, patch

from aros_research import history


class CaptureTests(TestCase):
    def setUp(self):
        self.step = {"id": "step", "ordinal": 1, "role": "Agent1", "status": "running",
                     "run_id": "a", "checkpoint": '{"working_directory":"work"}'}
        self.service = Mock()
        self.service.store.require.side_effect = lambda table, key: (
            self.step if table == "research_steps" else {"working_directory": "work"})
        self.service.store.transaction.return_value = nullcontext()
        self.service.store.one.return_value = None
        self.service.gateway.capabilities.return_value = {"workspace_snapshots": True}
        self.service._pending_decisions.return_value = False
        self.service.db.execute.side_effect = self.persist
        self.receipts = {}
        for name in ("result_text", "parse_meta_trace", "capture_execution_environments", "file_lock"):
            self.enterContext(patch.object(history, name, return_value=nullcontext()))

    def persist(self, sql, params):
        if "checkpoint" in params:
            self.step["checkpoint"] = params["checkpoint"]
        if "reference" in params:
            self.receipts[params["run"]] = json.loads(params["reference"])

    def capture(self):
        history.capture_run(self.service, {"kind": "core", "status": "completed", "session_id": "s",
            "step_id": "step", "id": self.step["run_id"], "snapshot": {}})

    def test_retry_reuses_its_receipt_but_a_continuation_gets_new_files(self):
        cache = {}
        self.service.gateway.snapshot_workspace.side_effect = lambda path, key: cache.setdefault(key, value)
        for run, value in (("a", "initial"), ("a", "retry"), ("b", "revised")):
            self.step["run_id"] = run
            self.capture()
        self.assertEqual(self.receipts, {"a": "initial", "b": "revised"})
        checkpoint = json.loads(self.step["checkpoint"])
        self.assertTrue(history._capture_matches(checkpoint, "b"))
        self.assertFalse(history._capture_matches(checkpoint, "a"))
        self.assertTrue(history._capture_matches({}, "b"))

    def test_late_success_does_not_clear_the_successor_error(self):
        def finish(path, key):
            self.step.update(run_id="b", checkpoint='{"workspace_snapshot_error":{"run_id":"b"}}')
            return "initial"
        self.service.gateway.snapshot_workspace.side_effect = finish
        self.capture()
        self.assertEqual(self.receipts, {"a": "initial"})
        self.assertEqual(json.loads(self.step["checkpoint"])["workspace_snapshot_error"]["run_id"], "b")
