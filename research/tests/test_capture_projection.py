import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock

from aros_research import outputs
from aros_research.core.dispatch import admit_step
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.history import fork
from aros_research.views import conversation, step_view


class CaptureProjectionTests(unittest.TestCase):
    def prepare_step(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        sid = service.create_session(goal="Compare observations.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", run)["step_id"]
        checkpoint = json.loads(service.store.require("research_steps", step)["checkpoint"])
        return service, sid, run, step, checkpoint

    def test_stale_snapshot_cannot_be_restored_by_replaying_a_pending_fork(self):
        service, sid, run, step, checkpoint = self.prepare_step()
        service.gateway = Mock()
        service.gateway.restore_workspace.side_effect = ConnectionError
        checkpoint["workspace_snapshot"] = {"relative_path": "study", "snapshot_id": "files"}
        def commit_files(source):
            checkpoint["workspace_capture"] = {"command_id": "step-files:" + source,
                                                "relative_path": "study", "working_directory": "."}
            with service.store.transaction(sid):
                service.db.execute("UPDATE research_steps SET status='committed',checkpoint=:checkpoint WHERE id=:id",
                                   {"id": step, "checkpoint": json.dumps(checkpoint)})
        commit_files(run)
        with self.assertRaises(ConnectionError):
            fork(service, sid, step, command_id="pending")
        commit_files("earlier")
        for command in ("pending", "fresh"):
            with self.assertRaisesRegex(ValueError, "earlier Run"):
                fork(service, sid, step, command_id=command)
        service.gateway.restore_workspace.assert_called_once()

    def test_mismatched_files_are_not_offered_as_current_or_archived_results(self):
        service, sid, run, step, checkpoint = self.prepare_step()
        db = service.db
        archived = {"source_run_id": run, "artifacts": [{"path": "temperature.csv"}],
                    "files": [{"artifact_index": 0, "mode": "snapshot", "snapshot_id": "files",
                               "path": "temperature.csv", "snapshot_path": "temperature.csv"}]}
        with service.store.transaction(sid):
            message = service.store.message(sid, "Agent1", [{"type": "text", "text": "Measured temperature"}],
                                             kind="response", step_id=step, source_run_id=run)
            outputs.associate(service, message, archived)
        for command, expected in [("step-files:previous", []), ("step-files:" + run, archived["files"]),
                                  ("legacy", archived["files"])]:
            checkpoint.update(workspace_capture={"command_id": command}, workspace_snapshot={"snapshot_id": "files"},
                              outputs=archived)
            with service.store.transaction(sid):
                db.execute("UPDATE research_steps SET checkpoint=:checkpoint,trace_record=:record WHERE id=:id",
                           {"id": step, "checkpoint": json.dumps(checkpoint), "record": json.dumps({"outputs": archived})})
            published = conversation(service, sid, message_ids=[message])["items"][0]["outputs"]
            full = step_view(service, sid, step)
            record = step_view(service, sid, step, view="record")
            for result in (published, full["outputs"], record["outputs"], full["checkpoint"]["outputs"]):
                self.assertEqual(result["files"], expected)
                self.assertEqual(result["artifacts"], archived["artifacts"])
            self.assertEqual(bool(full["checkpoint"]["workspace_snapshot"]), bool(expected))
            self.assertNotIn("capture_command", record)
