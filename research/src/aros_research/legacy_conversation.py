"""Preserve v08 dialogue authors and source identities during Session import."""
import json


def document(value):
    try:
        return json.loads(value)
    except (ValueError, TypeError):
        return value


def main_actor(value):
    if value in {"spirit", "Spirit", "SessionSpirit"}:
        return "SessionSpirit"
    return value if value in {"human", "Agent1", "Agent2", "Agent3", "Agent4"} else None


def conversation(operators, events, requests, steps):
    records, represented = [], set()
    roles = {step["ordinal"]: step["role"] for step in steps}

    def add(table, row, actor, text, suffix="", timestamp=None, **fields):
        if actor and isinstance(text, str) and text.strip():
            records.append({"id": f"legacy:{table}:{row['id']}{suffix}", "actor": actor,
                "kind": "legacy_" + table, "content": [{"type": "text", "text": text}],
                "created_at": timestamp if timestamp is not None else row.get("created_at", 0),
                "source_record": row, **fields})

    for row in operators:
        text, kind = row.get("text", ""), row.get("kind", "instruction")
        represented.add(f"human:{row['id']}")
        if kind == "dialogue_context":
            value = document(text)
            if not isinstance(value, dict):
                continue
            actor = main_actor(value.get("actor"))
            add("operator_messages", row, actor, value.get("text", ""),
                timestamp=value.get("created_at"), step_id=value.get("step_id"))
            if actor == "human":
                dialog, event = value.get("dialogue_id"), value.get("event_id")
                represented.add(f"dialogue:{dialog}:human" if event == dialog else f"dialogue:{dialog}:input:{event}")
            elif value.get("work_id"):
                represented.add(value["work_id"] + ":result")
        else:
            add("operator_messages", row, "SessionSpirit" if kind == "spirit_strategy" else "human", text)

    for row in requests:
        value = document(row.get("request_json"))
        value = value if isinstance(value, dict) else {}
        responder = value.get("responder") or {}
        actor = main_actor(responder.get("actor") or value.get("agent") or roles.get(row.get("step_id")) or "spirit")
        add("active_listening_requests", row, actor, row.get("agent_message", ""), ":question",
            step_id=row.get("step_id"), legacy_status=row.get("status"))
        add("active_listening_requests", row, "human", row.get("human_response", ""), ":reply",
            timestamp=row.get("resolved_at") or row.get("created_at", 0),
            step_id=row.get("step_id"), legacy_status=row.get("status"))
        represented.add(f"listening:{row['id']}")

    for row in events:
        if row.get("source_key") in represented:
            continue
        kind = row.get("kind", "")
        actor = None
        if kind in {"Human dialogue", "Human reply after branch join", "Human configuration edit", "Human configuration resolution"}:
            actor = "human"
        elif kind in {"Spirit guidance", "Completed Spirit judgment", "Completed Spirit interaction"}:
            actor = "SessionSpirit"
        elif kind.startswith("Completed ") and kind.endswith(" interaction"):
            actor = main_actor(kind[len("Completed "):-len(" interaction")])
        add("spirit_events", row, actor, row.get("content", ""), step_id=row.get("step_id"))
    return sorted(records, key=lambda item: item["created_at"] or 0)
