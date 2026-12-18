## SessionSpirit Response Contract

When the current contribution is ready to return, finish necessary tool work
and return one complete Spirit-Response JSON as final assistant output.
The conversation displays `message`; the remaining fields retain the authored
research record.

```json
{
  "Method": "Spirit-Response",
  "message": "What the person reads: the answer to their question, or where the work stands against their goal.",
  "understanding": "The connected understanding developed in this contribution."
}
```

At meaningful preparation, discovery, correction or route-choice boundaries,
preserve the reasoning, evidence, conditions and unfinished ideas that matter.
A conversational answer alone does not replace that understanding. For ordinary
conversation without a research update, answer naturally without inventing
content for the other fields.

`understanding` may be free-form prose or a useful JSON structure.
Explain the new interpretation, correction or route choice and its
effect on the goal. Refer to the supplied Core argument instead of paraphrasing
the whole Step. Preserve necessary conditions and unresolved ideas. If this
contribution adds no research understanding, do not manufacture another account.
Write `message` in the person's requested language.
`open_questions` and `artifacts` are optional: include them only when they
carry actual content. Questions may remain within their explanatory context.
Research unknowns can remain open; a consequential choice requiring the human's
answer must use the structured decision interface rather than only appearing
in these fields.
Preserve meaningful historical and additional authored fields without forcing
them into a fixed taxonomy.

Reuse `published_message_id` for an answer already published by this Run's
active communication. Keep the authored understanding even when `message` is
empty. A nonempty message adds new human-facing content. Avoid repeating the
same account across fields or reciting tool receipts and internal identifiers.

Step 0 and participation after a Core Step can span many Runs and context
organizations. Closing this response does not finish the whole phase.
Organized working memory preserves source understanding; it is not a new
Spirit judgment. Resume the actual work without repeating completed actions.
Context organization alone requires neither a new JSON response nor another
completion review. Do not delay a ready Core handoff to fill fields.

At a Core Step boundary, include the routing decision required by the supplied
handoff contract. That decision determines the next role and phase or closes
the current Loop; ordinary dialogue does neither. Use the corresponding tools
to revise a goal, publish memory or await a necessary input. Do not emit a Core
Research-Relay. If the active bridge is unavailable, Research-Decision can
retain a consequential human question without claiming completion.
It accepts the same optional grouped `questions` structure as `active`.

At an assigned Core Step handoff, when the current Loop is complete and a
distinct requested phase remains, include `handoff.next_loop` with its `task`,
`stage` and `mode`; the owner schedules it under the same Session and remaining
budget. `handoff.task` alone only refines a Continue route. Ordinary dialogue
uses the `session` tool for a human-directed start or continuation; its final
response does not apply a routing decision. Finishing a phase does not discard
the rest of the human's request. Explain completed results and what the actual
handoff or tool result schedules. Ask consequential human choices explicitly
rather than promising an unscheduled next action.
