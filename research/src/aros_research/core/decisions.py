"""Structured questions and their single, complete human response."""
from __future__ import annotations

from copy import deepcopy
import json

from . import active_numbers


def _text(value, label):
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{label} must be nonempty text")
    return value


def option_value(option):
    return option if isinstance(option, str) else option.get("value", option["label"])


def questions(value):
    if value is None:
        return None
    if not isinstance(value, list) or not value:
        raise ValueError("questions must be a nonempty list")
    identifiers = set()
    for item in value:
        if not isinstance(item, dict):
            raise ValueError("Each question needs an id, question and options")
        ident = _text(item.get("id"), "question id")
        _text(item.get("question"), "question")
        if ident in identifiers:
            raise ValueError("Question ids must be distinct")
        identifiers.add(ident)
        if "multiple" in item and type(item["multiple"]) is not bool:
            raise ValueError("multiple must be a boolean")
        options = item.get("options")
        if not isinstance(options, list):
            raise ValueError("Question options must be a list")
        values = set()
        for option in options:
            if isinstance(option, str):
                _text(option, "option")
            elif isinstance(option, dict):
                _text(option.get("label"), "option label")
                if "value" in option:
                    _text(option["value"], "option value")
                if "description" in option and not isinstance(option["description"], str):
                    raise ValueError("Option description must be text")
                if "recommended" in option and type(option["recommended"]) is not bool:
                    raise ValueError("recommended must be a boolean")
            else:
                raise ValueError("Options must be text or labeled choices")
            key = option_value(option)
            if key in values:
                raise ValueError("Option values must be distinct within a question")
            values.add(key)
    return deepcopy(value)


def response(question_list, answers):
    """Keep chosen values and original text, render readable prose in question order."""
    if not question_list:
        raise ValueError("This decision has no structured questions; supply answer text")
    if not isinstance(answers, list):
        raise ValueError("answers must be a list")
    by_id = {}
    for answer in answers:
        if not isinstance(answer, dict):
            raise ValueError("Each answer needs a question_id")
        ident = _text(answer.get("question_id"), "answer question_id")
        if ident in by_id:
            raise ValueError("Answer each question once")
        by_id[ident] = answer
    if set(by_id) != {item["id"] for item in question_list}:
        raise ValueError("Submit an answer for every requested question")
    result, sections = [], []
    for index, question in enumerate(question_list, start=1):
        answer = by_id[question["id"]]
        selected, text = answer.get("selected_options", []), answer.get("text", "")
        if not isinstance(selected, list) or any(not isinstance(item, str) for item in selected):
            raise ValueError("selected_options must be a list of option values")
        options = {option_value(option): option for option in question["options"]}
        if len(set(selected)) != len(selected) or any(item not in options for item in selected):
            raise ValueError("Select distinct values from this question's options")
        if not question.get("multiple", False) and len(selected) > 1:
            raise ValueError("This question accepts one suggested option plus free text")
        if not isinstance(text, str) or not (selected or text.strip()):
            raise ValueError("Each question needs a selection or free-text answer")
        result.append({"question_id": question["id"], "selected_options": list(selected), "text": text})
        lines = [f"{index}. {question['question']}"]
        lines.extend("- " + (options[key] if isinstance(options[key], str) else options[key]["label"])
                     for key in selected)
        if text:
            lines.append(text)
        sections.append("\n".join(lines))
    return "\n\n".join(sections), result


def _publication_events(service, sid, other):
    events = service.store.all("""SELECT e.kind,e.data,e.created_at,p.kind AS previous_kind,p.data AS previous_data
        FROM research_events e LEFT JOIN research_events p ON e.kind='decision_requested' AND p.seq=(
            SELECT MAX(seq) FROM research_events WHERE session_id=e.session_id AND seq<e.seq)
        WHERE e.session_id=:session AND e.kind IN ('decision_requested',:other) ORDER BY e.seq""",
        {"session": sid, "other": other})
    for event in events:
        data = json.loads(event["data"])
        if not data.get("message_id") and event["previous_kind"] == "message":
            # Older Sessions published the question immediately before its request.
            data["message_id"] = json.loads(event["previous_data"]).get("message_id")
        yield event["kind"], data, event["created_at"]


def prompt(decision):
    return {key: decision[key] for key in ("question", "options", "questions") if decision.get(key)}


def annotate(service, sid, messages, *, for_model=False, include_selections=False):
    """Join replies to their original publication, even on a reply-only page."""
    replies = {row["id"]: row for row in messages if row["kind"] == "decision_reply"}
    if not replies and not any(row["kind"] in {"communication", "decision_request"}
                               and row.get("actor", "human") != "human" for row in messages):
        return
    numbers = active_numbers.numbers(service, sid)
    for row in messages:
        if row["id"] in numbers:
            row["active_number"] = numbers[row["id"]]
    if not replies:
        return
    questions, matched = {}, {}
    for kind, data, _ in _publication_events(service, sid, "decision_resolved"):
        mid, did = data.get("message_id"), data["decision_id"]
        if kind == "decision_requested":
            questions[did] = mid
        elif mid in replies:
            matched[did] = replies[mid]
            if questions.get(did) in numbers:
                replies[mid]["active_number"] = numbers[questions[did]]
    if (for_model or include_selections) and matched:
        from .service import decoded
        params = {f"question{i}": key for i, key in enumerate(matched)}
        identifiers = ",".join(":" + key for key in params)
        params["session"] = sid
        fields = "question,options,questions" if for_model else "status,answers"
        for row in service.store.all(f"""SELECT id,{fields} FROM research_decisions
                WHERE session_id=:session AND id IN ({identifiers})""", params):
            message = matched[row["id"]]
            if for_model:
                message["in_reply_to"] = prompt(decoded(row, "options", "questions"))
            elif message["actor"] == "human" and row["status"] == "resolved" and row["answers"]:
                answers = json.loads(row["answers"])
                if any(a["selected_options"] for a in answers):
                    message["decision_answers"] = [
                        {"question_id": a["question_id"], "selected_options": a["selected_options"]}
                        for a in answers]


def records(service, rows):
    """Project the request's own published message, including the old event pair."""
    result = [dict(row) for row in rows]
    for row in result:
        for field in ("options", "questions", "answers"):
            if isinstance(row.get(field), str):
                row[field] = json.loads(row[field])
    sessions = {row["session_id"] for row in result}
    by_id = {row["id"]: row for row in result}
    for sid in sessions:
        candidates = {}
        for kind, data, created_at in _publication_events(service, sid, "decision_withdrawn"):
            decision = by_id.get(data.get("decision_id"))
            if decision is None or decision["session_id"] != sid:
                continue
            if kind == "decision_withdrawn":
                decision["withdrawal"] = {"reason": data["reason"], "created_at": created_at}
                continue
            mid = data.get("message_id")
            if mid:
                candidates[mid] = decision
        if not candidates:
            continue
        params = {f"message_{index}": mid for index, mid in enumerate(candidates)}
        identifiers = ",".join(":" + key for key in params)
        params["session"] = sid
        messages = service.store.all(f"""SELECT id,actor,step_id,kind FROM research_messages
            WHERE session_id=:session AND id IN ({identifiers})""", params)
        numbers = active_numbers.numbers(service, sid)
        for message in messages:
            decision = candidates[message["id"]]
            if (message["kind"] == "decision_request" and message["actor"] == decision["actor"]
                    and message["step_id"] == decision["step_id"]):
                decision["message_id"] = message["id"]
                decision["active_number"] = numbers[message["id"]]
    return result


def resolve_reference(service, sid, ref):
    if type(ref) is not int and not (isinstance(ref, str) and ref.isdecimal()):
        return ref
    # Share the same message/event pairing as the UI, including old Sessions
    # whose decision_requested events predate the message_id field.
    rows = service.store.all("""SELECT id,session_id,actor,step_id FROM research_decisions
        WHERE session_id=:session""", {"session": sid})
    for question in records(service, rows):
        if active_numbers.short_ref(question) == str(ref):
            return question["id"]
    raise ValueError("Use the number of a question in this Session")


def read(service, decision_id):
    return records(service, [service.store.require("research_decisions", decision_id)])[0]


def require_inquiry(service, run, tool_call_id, inquiry_id):
    """Keep the published question. Only the new call can wait for its answer."""
    from aros_research.spirit.communication import tool_result
    from aros_research.storage.sql import json_bool, json_text

    sid = run["session_id"]
    inquiry_id = resolve_reference(service, sid, inquiry_id)
    _text(inquiry_id, "inquiry_id")
    command = f"active:{run['id']}:{tool_call_id}"
    request = {"session_id": sid, "inquiry_id": inquiry_id, "run_id": run["id"], "tool_call_id": tool_call_id}
    with service.store.transaction(sid, command_id=command):
        saved = service.store.replay(command, "require_inquiry", request)
        if not saved:
            dialect = service.db.dialect
            if not service.store.one(f"""SELECT 1 FROM research_events WHERE session_id=:session
                    AND kind='decision_requested' AND {json_bool(dialect, 'data', 'inquiry')}
                    AND {json_text(dialect, 'data', 'decision_id')}=:id LIMIT 1""",
                    {"session": sid, "id": inquiry_id}):
                raise ValueError("Use the inquiry_id of a question in this Session")
            question = service.store.require("research_decisions", inquiry_id)
            if question["status"] == "pending":
                raise ValueError("This inquiry already has a waiting call")
            if question["status"] == "open":
                # Actor and Step still identify the author and original publication.
                service.db.execute("""UPDATE research_decisions
                    SET status='pending',run_id=:run,tool_call_id=:call WHERE id=:id AND session_id=:session""",
                    {"id": inquiry_id, "session": sid, "run": run["id"], "call": tool_call_id})
                service.store.event(sid, "inquiry_required", {"decision_id": inquiry_id, "actor": run["actor"]})
            saved = {"waiting": question["status"] == "open"}
            service.store.remember(command, "require_inquiry", request, saved)
        decision = read(service, inquiry_id)
        if saved["waiting"]:
            # Resolution or withdrawal owns the one outbox result, even on a late retry.
            status = "waiting_for_human" if decision["status"] == "pending" else "completed"
            return {"status": status, "decision": decision}
        result = {"decision_id": active_numbers.short_ref(decision), "status": decision["status"]}
        if decision["status"] == "resolved":
            result.update(human_response=decision["answer"], goal_revision_at_request=decision["goal_revision"])
            if decision["answers"] is not None:
                result["answers"] = decision["answers"]
        else:
            result["reason"] = decision["withdrawal"]["reason"]
        return {"status": "completed", "result": tool_result(tool_call_id, result)}


def withdraw(service, decision_id, *, reason, command_id):
    from aros_research.spirit.communication import tool_result

    _text(reason, "withdrawal reason")
    _text(command_id, "command_id")
    original = service.store.require("research_decisions", decision_id)
    session_id = original["session_id"]
    request = {"decision_id": decision_id, "reason": reason}
    with service.store.transaction(session_id, command_id=command_id):
        if not service.store.replay(command_id, "withdraw_decision", request):
            decision = service.store.require("research_decisions", decision_id)
            if decision["status"] not in ("pending", "open"):
                raise ValueError("Only an unanswered question can be withdrawn")
            service.db.execute("UPDATE research_decisions SET status='withdrawn' WHERE id=:id", {"id": decision_id})
            result = {"decision_id": decision_id, "status": "withdrawn", "reason": reason}
            if decision["status"] == "pending" and decision["tool_call_id"]:
                service.store.enqueue(session_id, decision["run_id"], "tool_result",
                    tool_result(decision["tool_call_id"], {**result, "decision_id": active_numbers.short_ref(read(service, decision_id))}),
                    f"decision-result:{decision_id}")
            elif decision["status"] == "pending" and decision["step_id"]:
                service.db.execute("""UPDATE research_steps SET status='continuation_ready'
                    WHERE id=:id AND status='waiting_for_human'""", {"id": decision["step_id"]})
            service.store.event(session_id, "decision_withdrawn", result)
            service.store.remember(command_id, "withdraw_decision", request, {"id": decision_id})
    return read(service, decision_id)


def withdrawn_inputs(service, run_ids):
    from aros_research.context.compiler import text_message
    from .store import encode

    if not run_ids:
        return []
    params = {f"run{index}": run_id for index, run_id in enumerate(sorted(run_ids))}
    names = ",".join(":" + key for key in params)
    rows = service.store.all(f"""SELECT * FROM research_decisions WHERE run_id IN ({names})
        AND status='withdrawn' AND tool_call_id IS NULL ORDER BY created_at,id""", params)
    return [text_message("decision-withdrawn:" + item["id"], "user", encode({
        "decision_id": item["id"], "status": "withdrawn", "reason": item["withdrawal"]["reason"]}))
        for item in records(service, rows)]
