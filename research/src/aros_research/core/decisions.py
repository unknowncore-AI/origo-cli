"""Structured questions and their single, complete human response."""
from __future__ import annotations

from copy import deepcopy
import json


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
        events = service.store.all("""SELECT e.kind,e.data,e.created_at,p.kind AS previous_kind,p.data AS previous_data
            FROM research_events e LEFT JOIN research_events p ON p.seq=(
                SELECT MAX(seq) FROM research_events WHERE session_id=e.session_id AND seq<e.seq)
            WHERE e.session_id=:session AND e.kind IN ('decision_requested','decision_withdrawn') ORDER BY e.seq""", {"session": sid})
        candidates = {}
        for event in events:
            data = json.loads(event["data"])
            decision = by_id.get(data.get("decision_id"))
            if decision is None or decision["session_id"] != sid:
                continue
            if event["kind"] == "decision_withdrawn":
                decision["withdrawal"] = {"reason": data["reason"], "created_at": event["created_at"]}
                continue
            mid = data.get("message_id")
            if mid is None and event["previous_kind"] == "message":
                # The old owner emitted this message immediately before the
                # decision event, under the same Session transaction lock.
                mid = json.loads(event["previous_data"]).get("message_id")
            if mid:
                candidates[mid] = decision
        if not candidates:
            continue
        params = {f"message_{index}": mid for index, mid in enumerate(candidates)}
        identifiers = ",".join(":" + key for key in params)
        params["session"] = sid
        messages = service.store.all(f"""SELECT id,actor,step_id,kind FROM research_messages
            WHERE session_id=:session AND id IN ({identifiers})""", params)
        for message in messages:
            decision = candidates[message["id"]]
            if (message["kind"] == "decision_request" and message["actor"] == decision["actor"]
                    and message["step_id"] == decision["step_id"]):
                decision["message_id"] = message["id"]
    return result


def read(service, decision_id):
    return records(service, [service.store.require("research_decisions", decision_id)])[0]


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
            if decision["status"] != "pending":
                raise ValueError("Only a pending decision can be withdrawn")
            service.db.execute("UPDATE research_decisions SET status='withdrawn' WHERE id=:id", {"id": decision_id})
            result = {"decision_id": decision_id, "status": "withdrawn", "reason": reason}
            if decision["tool_call_id"]:
                service.store.enqueue(session_id, decision["run_id"], "tool_result",
                    tool_result(decision["tool_call_id"], result), f"decision-result:{decision_id}")
            elif decision["step_id"]:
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
