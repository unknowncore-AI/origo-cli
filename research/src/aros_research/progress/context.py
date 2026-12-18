"""Small update inputs: prior landscape, original goal and fresh evidence."""
from __future__ import annotations

from functools import lru_cache
import json

from aros_research.context.compiler import text_message
from aros_research.core.store import encode
from .document import system_prompt
from .references import model_view
from .explanations import select_targets
from .output import instructions as output_instructions

INPUT_TOKENS = 24_000
OUTPUT_TOKENS = 8_192
EXPLANATION_OUTPUT_TOKENS = 2_048
OVERVIEW_OUTPUT_TOKENS = 2_048
EXPLANATION_MEDIA_TYPE = "text/markdown"


@lru_cache(maxsize=1)
def _counter():
    from aros_research.support_api import summary_counter
    return summary_counter() or (lambda text: len(text.encode("utf-8")))


def _excerpt(text, budget):
    count = _counter()
    if count(text) <= budget:
        return {"text": text}
    lower, upper = 0, len(text)
    while lower < upper:
        middle = (lower + upper + 1) // 2
        if count(text[:middle]) <= budget:
            lower = middle
        else:
            upper = middle - 1
    return {"text": text[:lower], "excerpt": True, "source_characters": len(text)}


def _evidence(item):
    if not item.get("parts"):
        return [{**{key: value for key, value in item.items() if key != "attempted"},
                 "queue_source_id": item["id"]}]
    result = []
    for part in item["parts"]:
        source = part["ref"]
        ref = {**part.get("request_ref", source)}
        if part.get("uri"):
            ref["uri"] = part["uri"]
        # Already queued observations keep their original identity on upgrade.
        ident = part.get("id") or f"native:{source['run_id']}:{source['revision']}:{source['message_id']}"
        result.append({"id": ident,
                       "event_seq": item["event_seq"], "kind": part["kind"], "text": part["text"],
                       "excerpt": True, "ref": ref, "queue_source_id": item["id"]})
    return result


def messages_for(request, *, prompt=None):
    """Render one frozen request with the current Tracer instructions."""
    request["step_explanation_media_type"] = EXPLANATION_MEDIA_TYPE
    wire, request["source_refs"] = model_view(request)
    previous = [text for target in wire.get("step_explanations", []) for text in target.get("previous_texts", [])]
    for text in previous:
        text.update(_excerpt(text["text"], max(1, INPUT_TOKENS // (4 * len(previous)))))
    goals = request["goal"]
    original = {"session_id": request["session_id"], "original_goal": goals["original"]}
    # The protected task keeps the current goal through context recovery.
    # The replaceable evidence message must not inject another copy of it.
    task = {"goal": {key: value for key, value in goals.items() if key != "original"},
            "step_explanations": [{key: target[key] for key in ("source_id", "ordinal", "languages")}
                                  for target in wire.get("step_explanations", [])]}
    wire.pop("goal")
    selected_prompt = system_prompt(
        explanations_only=request.get("explanations_only", False),
        include_step_guidance=bool(request.get("step_explanations")),
    ) if prompt is None else prompt
    return [text_message("progress-system", "system", selected_prompt),
            text_message("progress-goal", "user", encode(original)),
            text_message("progress-task", "user", encode(task)),
            text_message("progress-update", "user", json.dumps(wire, ensure_ascii=False, separators=(",", ":"))),
            text_message("progress-output", "user", output_instructions(request))]


def derived_message_ids(messages):
    """Evidence can be organized; goals, output instructions and exact targets stay native."""
    return [message["message_id"] for message in messages if message["message_id"] == "progress-update"]


def prepare(session, goal, previous, items, *, tools=(), name_session=False, step_explanations=(),
            overview_only=False, output_tokens=OUTPUT_TOKENS):
    """Keep complete previous interpretation; leave unselected events pending.

    An oversized individual source is explicitly excerpted, not silently
    summarized. Its exact reference remains available to the read tools.
    """
    prompt = system_prompt(include_step_guidance=bool(step_explanations) and not overview_only)
    goals = {"original": _excerpt(session["original_goal"], 3_000),
             "current": _excerpt(goal["goal"], 3_000), "revision": goal["revision"]}
    brief = {"session_id": session["id"], "goal": goals,
             "previous": previous, "fresh": []}
    if overview_only:
        brief["overview_only"] = True
    if name_session:
        brief["name_session"] = True
    count = _counter()
    tool_tokens = count(encode(list(tools)))
    targets = {ident: item for item in step_explanations
               for ident in item.get("source_ids", [item["source_id"]])}
    explanation_limit = max(1, (output_tokens - OVERVIEW_OUTPUT_TOKENS) // EXPLANATION_OUTPUT_TOKENS)

    def render(fresh):
        brief["fresh"] = fresh
        brief["step_explanations"] = select_targets(step_explanations, fresh, limit=explanation_limit)
        # The identity and original goal stay byte-identical across batches.
        # Fresh evidence comes last instead of sorting it ahead of stable context.
        messages = messages_for(brief, prompt=prompt)
        return messages, count(encode(messages)) + tool_tokens

    _, base = render([])
    if INPUT_TOKENS - base < 256:
        raise ValueError("The saved Progress landscape leaves no room for fresh evidence")
    selected, consumed = [], 0
    for item in items:
        target = targets.get(item["id"])
        group = [{**part, **_excerpt(part["text"], 8_000)} for part in _evidence(item)]
        _, total = render([*selected, *group])
        if target and not any(item["id"] in entry["queue_source_ids"] for entry in brief["step_explanations"]):
            break
        if selected and total > INPUT_TOKENS:
            break
        if total > INPUT_TOKENS:
            # Fit the actual independently citable messages, not the aggregate
            # scheduling excerpt. Preserve every reference in this source group.
            def clipped(length):
                return [{**part, "text": part["text"][:length], "excerpt": True,
                         "source_characters": part.get("source_characters", len(part["text"]))}
                        for part in group]

            _, minimum = render(clipped(0))
            if minimum > INPUT_TOKENS:
                raise ValueError("Progress source references exceed the remaining input capacity")
            lower, upper = 0, max(len(part["text"]) for part in group)
            while lower < upper:
                middle = (lower + upper + 1) // 2
                _, size = render(clipped(middle))
                if size <= INPUT_TOKENS:
                    lower = middle
                else:
                    upper = middle - 1
            group = clipped(lower)
        selected.extend(group)
        consumed += 1
        _, total = render(selected)
        if INPUT_TOKENS - total < 256:
            break
    messages, _ = render(selected)
    return brief, messages, consumed
