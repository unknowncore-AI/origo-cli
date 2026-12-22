"""Request-specific Tracer output instructions over the existing task flags."""

LANDSCAPE = """- summary: a brief explanation of the goal, result so far and remaining question.
- focus: current research task and what it should resolve; empty when none is established.
- phases: exactly three {id, kind, status, items} objects.
  kind: alignment | research | delivery, one object per kind.
  status: planned | active | completed | revisited.
  Fixed Phase headings are supplied by the product; no title or Phase summary is required.
  items: [{id, text, status, source_ids}], at most three per kind.
  text: one single-line section title, 4–12 Chinese characters or 2–6 English words;
  no explanatory sentences, paragraphs or lists. Keep the essential scientific term.
  status: pending | active | done | blocked.
- next: an array of plain strings, one per recorded next action with its purpose or prerequisite;
  each entry is text, not an object. Use [] when none was selected.
Keep Phase and item IDs unique within their respective collections.
These are top-level fields, not a nested landscape object."""

SUMMARIES = """- step_explanations: [{source_id, language, text}], one entry for every listed
  Step/language pair. text is one presentation page in the requested reading language, using Markdown,
  in the form the attached guidance and examples show. Select one central contribution; it becomes a
  one-sentence "# " title. Then the five "## " parts in order: the question, what was done, the result,
  the progress toward the goal, the next action. Each part is one plain sentence, the result two at
  most: about 130 Chinese characters or 85 English words under the title. Follow the reading scale of
  the example pages, regardless of the volume of source notes. Secondary findings, detailed inventories
  and the next agent's work programme stay in the source records. Choose at most four central quantities,
  each with its meaning, unit and comparison; at most one formula, with its symbols defined next to it.
  Do not use unexplained symbol strings, identifiers or value lists in prose.
  Copy the supplied source_id and language; omit ordinal.
  Return an empty array when no Step Summaries are requested."""

MAP = """- memory: {overview, focus, threads}, containing only changed fields and threads.
  focus: array of thread IDs, usually up to four.
  threads: [{id, title, text, source_ids, links}].
  links: [{target, relation}], naming a thread ID and its actual relationship.
  Use an empty object when the research map has no useful change."""


def instructions(request):
    if request.get("explanations_only"):
        task = (
            "Rewrite only the listed Step Summaries from their frozen evidence, not later research. "
            "Use the current instructions for their form instead of copying the previous wording. "
            "Return only step_explanations; leave the global landscape, Session title and research map unchanged.\n"
            + SUMMARIES)
    else:
        task = (
            "Reorganize the saved Progress overview from the goal, map and recorded findings. "
            "Preserve established meaning and Phase statuses; leave Step Summaries and the map unchanged.\n"
            if request.get("overview_only") else
            "Update the global Progress landscape, every listed Step Summary and any changed research-map entries "
            "together. "
            "Step Summaries alone do not complete this task.\n")
        task += LANDSCAPE
        if request.get("name_session"):
            task += (
                "\n- title: name the research topic, task and intended result in the human's language. "
                "Use a short natural phrase, preserving technical terms, not temporary status or the assistant's name.")
        if not request.get("overview_only"):
            task += "\n" + SUMMARIES + "\n" + MAP
    return (
        "# Output for this task\nReturn one complete, concise JSON object.\n"
        + task + "\nUse supplied rN references only in source_id/source_ids, never in human-facing prose. "
        "Do not add a sources array. Text fields are strings."
        + ("" if request.get("explanations_only") else
           " A landscape replacement must include phases; empty items, next and unrequested "
           "step_explanations do not require invented work.")
    )
