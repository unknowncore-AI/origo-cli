"""Memory task ancestry and the central child-work callback contract."""
from copy import deepcopy

from aros_research.ttcs import Conflict, NotReady
from aros_research.loop_compat import metadata


def freeze_parent(session_id, parent):
    if parent is None:
        return None
    if (not isinstance(parent, dict) or set(parent) != {"run_id", "domain"}
            or not isinstance(parent["run_id"], str) or not parent["run_id"]):
        raise ValueError("Memory parent needs its original run_id and domain")
    parent = metadata(parent)
    domain = parent["domain"]
    if (not isinstance(domain, dict) or set(domain) - {"kind", "id", "session_id", "loop_id", "step_id"}
            or domain.get("session_id") != session_id or not domain.get("id")
            or domain.get("kind") not in {"research_step", "spirit"}
            or any(not isinstance(value, str) or not value for value in domain.values())):
        raise ValueError("Memory delegation needs the original Main domain in this Session")
    return deepcopy(parent)


def task_domain(session_id, job_id, parent=None):
    parent = metadata(parent)
    domain = {"kind": "research_task", "id": job_id, "session_id": session_id}
    if parent is not None:
        domain.update({key: parent["domain"][key] for key in ("loop_id", "step_id") if key in parent["domain"]})
    return domain


def inspect_children(callback, binding, snapshot, *, required=False):
    if callback is None:
        if required:
            raise NotReady("Reconnect this Memory task's child_work callback before accepting its result")
        return {"pending": [], "messages": []}
    result = callback(deepcopy(binding), deepcopy(snapshot))
    if (not isinstance(result, dict) or not isinstance(result.get("pending"), list)
            or not isinstance(result.get("messages"), list)):
        raise ValueError("child_work must return pending and messages lists")
    messages = result["messages"]
    deliveries = result.get("initial_job_deliveries", [])
    if (not isinstance(deliveries, list) or any(not isinstance(value, str) or not value for value in deliveries)
            or len(set(deliveries)) != len(deliveries)):
        raise ValueError("initial_job_deliveries must name distinct native job IDs")
    if (any(not isinstance(message, dict) or message.get("role") != "user"
            or not isinstance(message.get("message_id"), str) or not message["message_id"]
            or not isinstance(message.get("content"), list) or not message["content"] for message in messages)
            or len({message["message_id"] for message in messages}) != len(messages)):
        raise ValueError("Child results need distinct stable native user messages")
    return deepcopy(result)


def append_messages(spec, messages):
    present = {message["message_id"]: message for message in spec["messages"]}
    for message in messages:
        old = present.get(message["message_id"])
        if old is not None:
            if any(old.get(key) != message.get(key) for key in ("role", "content")):
                raise Conflict("A child-result message identity already names different content")
        else:
            spec["messages"].append(deepcopy(message))
            present[message["message_id"]] = message
    return spec


def unread_inputs(snapshot, messages, *, run_suffix=False):
    end = max((index for index, message in enumerate(snapshot["messages"])
               if message["role"] == "assistant"), default=-1)
    seen = {message["message_id"] for message in snapshot["messages"][:max(end, 0)]}
    return [message for message in messages if message["message_id"] not in seen and not
            (run_suffix and any(value.startswith(message["message_id"] + ":") for value in seen))]


CHILD_FEEDBACK = ("Continue this same Memory task using the new inputs and completed delegated results below. "
                  "The earlier narrative is a retained candidate, not the final integrated memory. "
                  "Preserve completed actions, incorporate the results and their conditions, "
                  "and return one complete narrative. Do not repeat the child tasks.")
