"""Small update inputs: prior landscape, original goal and fresh evidence."""
from __future__ import annotations

import json

from aros_research.context.compiler import text_message
from aros_research.context.measurement import text_size
from aros_research.core.store import encode
from .document import system_prompt
from .references import model_view
from .explanations import select_targets
from .output import instructions as output_instructions
from .sources import STEP_RECORDS, _clip, support_excerpt

INPUT_TOKENS = 24_000
SOURCE_TOKENS = 8_000
OUTPUT_TOKENS = 8_192
EXPLANATION_OUTPUT_TOKENS = 2_048
OVERVIEW_OUTPUT_TOKENS = 2_048
EXPLANATION_MEDIA_TYPE = "text/markdown"


def automatic(request):
    """Explicit overview and Step refreshes remain available during a pause."""
    return not (request.get("overview_only") or request.get("explanations_only"))


def _excerpt(text, budget):
    if text_size(text) <= budget:
        return {"text": text}
    lower, upper = 0, len(text)
    while lower < upper:
        middle = (lower + upper + 1) // 2
        if text_size(text[:middle]) <= budget:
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


def _trace_input(request, index, text, length, prompt):
    body = _clip(text, length)
    if text_size(body) > SOURCE_TOKENS:
        return None
    trial = request["fresh"].copy()
    part = {**trial[index], "text": body, "excerpt": length < len(text)}
    if part["excerpt"]:
        part["source_characters"] = len(text)
    else:
        part.pop("source_characters", None)
    trial[index] = part
    messages = messages_for({**request, "fresh": trial}, prompt=prompt)
    return part, messages, text_size(encode(messages))


def expand_traces(request, messages, tools, read, *, capacity=None):
    fresh = request["fresh"]
    for index, item in enumerate(fresh):
        if item["kind"] not in STEP_RECORDS or not item.get("excerpt"):
            continue
        text = read(item)
        if not text or len(text) <= len(item["text"]):
            continue
        if capacity is None:
            capacity = INPUT_TOKENS - text_size(encode(list(tools)))
        lower = 0 if item.get("source_characters") else len(item["text"])
        upper = len(text)
        length = min(upper, 2 * max(1, len(item["text"])))
        while lower < upper:
            trial = _trace_input(request, index, text, length, messages[0]["content"][0]["text"])
            if trial and trial[2] <= capacity:
                fresh[index], messages, size = trial
                if size == capacity:
                    return messages
                lower = length
            else:
                upper = length - 1
            length = min(upper, 2 * length) if upper == len(text) else (lower + upper + 1) // 2
    return messages


def _fit(upper, capacity, render):
    best = render(0)
    if best[-1] > capacity:
        raise ValueError("Progress source references exceed the remaining input capacity")
    lower = 0
    while lower < upper:
        middle = (lower + upper + 1) // 2
        trial = render(middle)
        if trial[-1] <= capacity:
            best, lower = trial, middle
        else:
            upper = middle - 1
    return best


def rewrite_messages(request, tools, originals, previews):
    capacity = INPUT_TOKENS - text_size(encode(list(tools)))

    def read(item):
        return originals[item["id"]]["text"]

    def shorten(item, length):
        if len(item["text"]) <= length:
            return item
        parts = previews.get(item["id"])
        if not length:
            text = ""
        elif parts:
            text = support_excerpt(*parts, length)
        else:
            text = _clip(item["text"], length, marker="…")
        return {**item, "text": text, "excerpt": True}

    def bounded(item):
        text = item["text"]
        if len(text.encode("utf-8")) <= SOURCE_TOKENS or text_size(text) <= SOURCE_TOKENS:
            return item

        def trial(length):
            part = shorten(item, length)
            return part, text_size(part["text"])

        return _fit(len(text), SOURCE_TOKENS, trial)[0]

    items = [bounded(item) for item in request["fresh"]]
    request["fresh"] = items
    messages = messages_for(request)
    if text_size(encode(messages)) <= capacity:
        return expand_traces(request, messages, tools, read, capacity=capacity)

    prompt = messages[0]["content"][0]["text"]
    primary = {}
    base = {**request, "fresh": [item if item["kind"] in STEP_RECORDS else shorten(item, 0) for item in items]}
    baseline = messages_for(base, prompt=prompt)
    if text_size(encode(baseline)) <= capacity:
        expand_traces(base, baseline, tools, read, capacity=capacity)
        primary = {item["id"]: item for item in base["fresh"] if item["kind"] in STEP_RECORDS}

    def render(length):
        fresh = [primary.get(item["id"]) or shorten(item, length) for item in items]
        trial = messages_for({**request, "fresh": fresh}, prompt=prompt)
        return fresh, trial, text_size(encode(trial))

    request["fresh"], messages, _ = _fit(max(len(item["text"]) for item in items), capacity, render)
    return messages


def prepare(session, goal, previous, items, *, tools=(), name_session=False, step_explanations=(),
            overview_only=False, output_tokens=OUTPUT_TOKENS):
    """Keep complete previous interpretation; leave unselected events pending.

    An oversized individual source is explicitly excerpted, not silently
    summarized. Its exact reference remains available to the read tools.
    """
    prompt = system_prompt(include_step_guidance=bool(step_explanations) and not overview_only)
    goals = {"original": _excerpt(session["original_goal"], 3_000),
             "current": _excerpt(goal["goal"], 3_000), "revision": goal["revision"]}
    brief = {"session_id": session["id"], "goal": goals, "previous": previous}
    if overview_only:
        brief["overview_only"] = True
    if name_session:
        brief["name_session"] = True
    tool_tokens = text_size(encode(list(tools)))
    targets = {ident: item for item in step_explanations
               for ident in item.get("source_ids", [item["source_id"]])}
    explanation_limit = max(1, (output_tokens - OVERVIEW_OUTPUT_TOKENS) // EXPLANATION_OUTPUT_TOKENS)

    def render(fresh):
        selected = select_targets(step_explanations, fresh, limit=explanation_limit)
        request = {**brief, "fresh": fresh, "step_explanations": selected}
        messages = messages_for(request, prompt=prompt)
        return request, messages, text_size(encode(messages)) + tool_tokens

    request, messages, base = render([])
    if INPUT_TOKENS - base < 256:
        raise ValueError("Progress instructions, tools and prior context leave no room for fresh evidence")
    consumed = 0
    for item in items:
        target = targets.get(item["id"])
        group = [{**part, **_excerpt(part["text"], SOURCE_TOKENS)} for part in _evidence(item)]
        candidate, rendered, total = render([*request["fresh"], *group])
        if target and not any(item["id"] in entry["queue_source_ids"] for entry in candidate["step_explanations"]):
            break
        if consumed and total > INPUT_TOKENS:
            break
        if total > INPUT_TOKENS:
            def clipped(length):
                return [{**part, "text": part["text"][:length], "excerpt": True,
                         "source_characters": part.get("source_characters", len(part["text"]))}
                        for part in group]

            candidate, rendered, total = _fit(max(len(part["text"]) for part in group), INPUT_TOKENS,
                                              lambda length: render(clipped(length)))
        request, messages = candidate, rendered
        consumed += 1
        if INPUT_TOKENS - total < 256:
            break
    return request, messages, consumed
