from pathlib import Path
import tempfile
import unittest

from aros_research.core.service import ResearchService
from aros_research.database import connect
from aros_research.views import conversation


class ReplySelectionTests(unittest.TestCase):
    def test_only_the_answered_message_carries_its_values_in_question_order(self):
        root = tempfile.TemporaryDirectory()
        self.addCleanup(root.cleanup)
        db = connect(Path(root.name) / "research.sqlite")
        self.addCleanup(db.close)
        service = ResearchService(db, None)
        options = [{"label": "Spectrum", "value": value} for value in ("blue", "red")]
        questions = [{"id": key, "question": key + "?", "options": options} for key in ("z", "a")]
        for sid, value in (("one", "red"), ("two", "blue")):
            service.create_session("Compare", session_id=sid, workspace_root=root.name,
                scope={"user_id": "u", "workspace_id": "w"}, model={"model": "fixture"},
                sync_instruction_files=False)
            question = service.request_decision(sid, "Detector", [], actor="Agent1", questions=questions)
            service.resolve_decision(question["id"], answers=[
                {"question_id": "a", "selected_options": [value]}, {"question_id": "z", "text": "Spectrum"}])

        for sid, value in (("one", "red"), ("two", "blue")):
            before, = conversation(service, sid, limit=1)["items"]
            self.assertEqual(before["active_number"], 1)
            self.assertNotIn("decision_answers", before)
            reply, = conversation(service, sid, limit=1, include_selections=True)["items"]
            self.assertEqual(reply.pop("decision_answers"), [
                {"question_id": "z", "selected_options": []},
                {"question_id": "a", "selected_options": [value]}])
            self.assertEqual(reply, before)
            plain = service.request_decision(sid, "Again?", [], actor="Agent2", questions=questions)
            service.resolve_decision(plain["id"], "Spectrum")
            page = conversation(service, sid, include_selections=True)
            self.assertEqual([m["id"] for m in page["items"] if "decision_answers" in m], [reply["id"]])
