from pathlib import Path
import tempfile
import unittest

from aros_research import outputs
from aros_research.core.dispatch import admit_step, prepare_run
from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.views import conversation


class StepResponseTests(unittest.TestCase):
    def test_selected_responses_keep_their_own_outputs_and_cursor(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        session = service.create_session(goal="Compare the fits.", scope={"user_id": "u", "workspace_id": "w"},
            workspace_root=root.name, model={"model": "fixture"}, sync_instruction_files=False)
        sid = session["id"]
        service.start_loop(sid, include_snapshot=False)
        run = admit_step(service, sid, execution_allowed=True)
        step = service.store.require("research_runs", run)["step_id"]

        def post(text, source, kind="response"):
            return service.store.message(sid, "Agent1", [{"type": "text", "text": text}],
                                         kind=kind, step_id=step, source_run_id=source)

        with service.store.transaction(sid):
            older = post("Earlier result", None)
            final = post("Final result", run)
            outputs.associate(service, final, {"source_run_id": run, "artifacts": [{"path": "fit.csv"}]})
            post("Side dialogue", "independent")
            post("Progress", run, kind="communication")

        page = conversation(service, sid, response_step_id=step, limit=1)
        self.assertTrue(page["has_more"])
        self.assertEqual([item["id"] for item in page["items"]], [final])
        self.assertEqual(page["items"][0]["outputs"]["artifacts"], [{"path": "fit.csv"}])
        prior = conversation(service, sid, response_step_id=step, before=page["next_before"])
        self.assertEqual([item["id"] for item in prior["items"]], [older])
        self.assertIsNone(prior["items"][0]["outputs"])
        self.assertEqual(conversation(service, sid, response_step_id="unrelated")["items"], [])
        with self.assertRaises(ValueError):
            conversation(service, sid, response_step_id=step, message_ids=[final])

        with service.store.transaction(sid):
            review = prepare_run(service, service.context_state(sid), actor="SessionSpirit", kind="spirit",
                                 messages=[], step=service.store.require("research_steps", step), step_handoff=True)
            published = service.store.message(sid, "SessionSpirit", [{"type": "text", "text": "Revised fit"}],
                                              step_id=step, source_run_id=review["id"], source_tool_call_id="send")
            outputs.associate(service, published, {"source_run_id": review["id"], "artifacts": [{"path": "final.csv"}]})
            service.store.message(sid, "SessionSpirit", [{"type": "text", "text": "Later note"}],
                                  step_id=step, source_run_id=review["id"], source_tool_call_id="note")
        handoff = conversation(service, sid, response_step_id=step, limit=1)
        self.assertEqual([item["id"] for item in handoff["items"]], [published])
        self.assertEqual(handoff["items"][0]["outputs"]["artifacts"], [{"path": "final.csv"}])
