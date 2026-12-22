"""Dialogue-owned closing instructions for the shared Harness."""

from aros_research.context.meta_trace import MODES, ROLES, PHASES
from .communication import final_decision_contract


def response_contract(actor):
    """The normal response contract for a dialogue, including native branches."""
    if actor == "SessionSpirit":
        method = "Spirit-Response"
        fields = "message and any substantive authored research content"
        record = (
            "Preserve authored understanding, open_questions and artifacts even when message is empty. "
            "Write understanding in English by default, following explicit language requirements. "
            "Explain new findings or interpretation with their conditions, corrections and unfinished "
            "ideas; refer to supplied arguments instead of paraphrasing them. open_questions and artifacts are optional; "
            "include them only when they carry actual content. Keep meaningful historical fields. "
            "The conversation displays message, not the authored research fields. These records do not "
            "execute instructions or publish Session memory. Preparation and participation after a Core "
            "Step can span many Runs. Organized working memory is source material, not a new Spirit judgment; "
            "context organization alone requires neither a new JSON response nor another completion review. "
        )
    elif actor in ROLES:
        method = "Main-Response"
        fields = "message and artifacts"
        record = (
            "Keep the substantive answer, reasoning, conditions, corrections and unfinished "
            "work in message, with actual artifact references in artifacts. "
        )
    else:
        raise ValueError("A dialogue response requires an actual Main actor")

    response = (
        f'Return one complete JSON object with "Method": "{method}", {fields} '
        "directly as final assistant output. Write message in the person's requested language. "
        "This publishes the answer without an active call. "
        "Use saved evidence and completed tool results; distinguish actual changes from proposals. "
        + record +
        'If active(mode="communication") already published a sufficient answer in this Run, '
        'copy its returned published_message_id and set message to "" (or omit it). '
        "The publication receipt needs no acknowledgement or additional closing message. "
        "Do not repeat that answer or reuse a parent Run's publication id. A nonempty message "
        "publishes new human-facing content: retain later findings and corrections even when "
        "published_message_id is present. Do not manufacture content to fill fields. "
    )
    scope = (
        "The final response itself does not commit a Core Step or advance an Agent Loop. "
        "During working turns, an independent Main dialogue can use the session tool to "
        "carry out a human-directed start or continuation; use its actual return as the "
        "record of scheduling. "
        "Do not emit Core Meta-Trace or Research-Relay. Report completion from actual research records; "
        "closing this Run does not establish it. Preserve unresolved work for continuation. "
        "Final JSON does not execute tools or apply Session changes. "
    )
    if actor == "SessionSpirit":
        scope += (
            "The initial goal opens preparation. Resolve consequential ambiguity with the human; "
            "a clear instruction to perform the aligned work needs no repeated confirmation. "
            "When starting a Loop, choose its first Core with agent and phase. Set delivery=true "
            "only for an agreed delivery after research. Ordinary handoffs continue autonomously. "
            "New objectives, material scope or investment changes "
            "need a substantive human choice, not a request to configure Steps. "
        )
    return response + scope


def completion_contract(stage=None):
    judgment = (
        'This is the Spirit review of an Agent4 End candidate, not ordinary dialogue. '
        'Return a Spirit-Response with completion="complete" or "continue" and a nonempty '
        'completion_reason explaining how the results address the current goal and latest human corrections. '
        'Retain the wider Session goal and its remaining obligations without adding them all to this Loop. '
    )
    if stage:
        judgment += (
            'For an explicit human instruction to end the authorized work without further delivery, '
            'use completion="stop" with source_message_id pointing to that human instruction; retain '
            'unresolved conditions and do not claim them solved. A prior assistant suggestion is not '
            'a human stop. Neither completion nor stop overrides a Session pause or cancellation. '
        )
        if stage == "research":
            judgment += (
                'This is the research Agent Loop. Use complete when the substantive '
                'research obligations of this Loop are genuinely fulfilled, with the findings, conditions and usable '
                'source material ready for delivery. Complete closes only this Agent Loop and preserves '
                'its handoff; it does not by itself establish the whole Session goal is finished. '
                'Existing report drafts are inputs to delivery, not proof that that Agent Loop has occurred. '
                'Explain established results and their implications. If agreed_delivery is in the context, '
                'the owner schedules that delivery once after complete, preserving hard limits and human controls. '
                'Do not ask for duplicate approval of that agreed work. Without agreed delivery, discuss useful '
                'follow-up and use a real human instruction before starting a new objective. '
            )
        else:
            judgment += (
                'This is the Delivery Agent Loop. Use complete when the actual deliverables meet '
                'the human requirements. Communicate the results, reasoning, evidence, conditions, limitations and usable '
                'files coherently. A saved report, successful tests or a completed '
                'previous Agent Loop alone do not establish that. Complete closes this Delivery Agent Loop without '
                'automatically starting another Agent Loop. '
            )
    else:
        judgment += (
            'Use complete when the current goal is genuinely achieved or the human explicitly ends the '
            'authorized work; in the latter case retain unresolved conditions without claiming them solved. '
            'Complete ends the current Agent Loop under its original contract. '
        )
    return judgment + (
        'Optional improvements or new topics are not unfinished obligations. Use continue only for substantial work still '
        'required by that goal and subsequent human corrections, with a credible direction and the reason further work can help. '
        'Do not continue merely because a prior review continued, or complete because time, '
        'budget, difficulty or an End record suggests stopping. Respect explicit human completion, '
        'pause and cancellation. Do not replace the goal with your own proposal. '
        'The Research owner consumes this explicit judgment once; continue returns the SAME Agent Loop '
        'to Agent1 with all Steps and budgets retained. '
        'This does not start a new topic or authorize more budget. Communicate major findings '
        'and use active(mode="decision") when a consequential human choice is '
        'needed, instead of repeatedly continuing an unchanged impasse. '
        'Keep the authored understanding, including the conditions and evidence behind this judgment, '
        'even when message is empty. Understanding may be rich free-form prose or a useful JSON structure. '
        'open_questions and artifacts are optional: include them only when they carry actual content, '
        'without empty placeholders. Preserve historical fields and their meaning. '
        'The conversation displays message, not these research fields. '
        'A sufficient active publication may be '
        'referenced without a duplicate message; completion and completion_reason are still required. '
        'This terminal-review contract replaces the ordinary dialogue prohibition on Agent Loop '
        'judgment for this Run only. Do not emit a Core Meta-Trace or replay completed tools. '
    )


def handoff_contract():
    """Spirit owns the next route after every completed Core contribution."""
    return (
        'Return one complete JSON object with "Method": "Spirit-Response" and a "handoff" object. '
        'Method and handoff are sibling fields at the top level. Include authored understanding alongside them for End or when a new insight matters. '
        'For a straightforward Continue, Method and handoff suffice. '
        'Use handoff.state="Continue" with handoff.agent and handoff.phase for the next Core Step, '
        'or handoff.state="End" when this Loop has fulfilled its responsibility. '
        f"Choose agent from {', '.join(ROLES)}, and phase from {', '.join(PHASES)}. "
        "These choices follow the actual next research need, without fixed rotation. "
        "Consider what remains unresolved in the current goal and latest human instructions. "
        "Explain consequential changes in understanding or direction. "
        "The Core Research-Relay offers a judgment and suggested responsibility; its completion "
        "claim does not establish that the requested work is fulfilled. Judge the current result's "
        "substance and usability. Reuse source content and tool observations already supplied; "
        "partial excerpts establish only what they show. When missing content could change the "
        "decision, read that part of the current work through its available references. "
        "Do not repeat completed operations or describe unobserved content as inspected. "
        "Write understanding in English by default, following explicit language requirements. "
        "Put useful guidance for Core in understanding. The route is internal. "
        "Communicate with the human through active during working turns. "
        "Carry forward human requirements and consequential findings, then reconsider restrictions "
        "introduced by earlier agents. Fixing conditions for one comparison does not freeze future "
        "research. A failed implementation, assumption or special case rules out only what was "
        "actually established; retain the reason and conditions before rejecting a broader approach. "
        "When local refinement no longer addresses the remaining difficulty, revise the assumption, "
        "representation or method that limits it. Preserve useful results without requiring minor "
        "record edits or another plan before substantive work that can already proceed. "
        "Give Core the research question and consequential constraints, not a prescribed conclusion "
        "or a replay of the whole record. "
        "Keep this contribution focused on understanding, strategy and collaboration; delegate "
        "substantial derivation, computation, experiments and implementation to Core or Scaling. "
        "If a necessary input is missing and no related work can proceed, use the existing "
        'active(mode="decision") for a human choice or session.wait_for for a concrete external '
        "result. That wait is persistent; resume this same handoff when it arrives. Do not poll "
        "with model calls or return Continue solely to occupy the next Step. "
        "Any Core role can propose End. End closes this Loop; it does not establish all Session goals are complete. "
        "Compare the finished phase with the original human objective and latest instructions. "
        "For a distinct remaining phase already requested by the human, use End with handoff.next_loop "
        f"containing stage (research or delivery) and mode ({', '.join(MODES)}). "
        "To choose its starting route, include agent and phase together in next_loop. "
        "The owner schedules that phase once after this handoff and its owned work settle, retaining the "
        "same Session, goal and remaining budget. End does not cancel unfinished tasks. For blocked work, "
        "use its control action to cancel it only if it is no longer needed, return Continue for the remaining "
        "research, or use the existing decision or wait tool for a necessary input. Preserve completed results. "
        "Research can hand off to further research; delivery "
        "is appropriate when the research is ready for it. Do not substitute a report for unresolved "
        "research requirements. Without a distinct phase, use Continue with the next role and phase. "
        "A narrower plan authored by an agent does not cancel broader human requirements. "
        "For research with agreed_delivery, End hands off once to that already requested deliverable; "
        "do not ask again merely to cross that internal stage boundary. If the human explicitly ends work "
        "without that delivery, use End with completion=stop and source_message_id citing the instruction. "
        "A genuinely new objective or increased investment needs the human's substantive choice. "
        "Pause, cancellation and exhausted resources are runtime events, "
        "not scientific completion. Preserve meaningful uncertainty without inventing extra work. "
        "Only when all requested work ends, deliver any unpublished answer in message in the person's "
        "requested language, with the relevant files in artifacts. "
        "When a human choice is necessary, ask through the existing decision interface. Do not promise "
        "ongoing work unless the handoff actually schedules it; optional ideas need no automatic new Loop."
    )


def policy(actor, kind, *, terminal_review=False, step_handoff=False, stage=None):
    """Close a Spirit or independent Main Run, never a Core research Step."""
    kinds = {"spirit", "branch"} if actor == "SessionSpirit" else {"dialogue", "branch"}
    if kind not in kinds:
        raise ValueError("Dialogue finalization requires SessionSpirit spirit/branch or Core dialogue/branch")
    if (terminal_review or step_handoff) and (actor != "SessionSpirit" or kind != "spirit"):
        raise ValueError("Only a SessionSpirit boundary Run reviews a Core End candidate")
    contract = handoff_contract() if step_handoff else completion_contract(stage) if terminal_review else response_contract(actor)
    closing = (
        "The runtime closing boundary does not require human approval or authorize extra "
        "budget. Do not invent a decision request just to finish. "
    )
    return {
        "last_work_instructions": (
            f"This is the final working turn of the current {actor} {kind} Run. "
            "Finish the current causal chain with at most one coherent tool batch if needed. "
            "Do not open a new line of work or repeat completed operations. If no tool work "
            "remains, return the final response now; otherwise return it after this batch. "
            + closing + contract
        ),
        "final_response_instructions": (
            f"Finalize the current {actor} {kind} Run now. Do not call tools or merely write "
            "the response to a file. Return the final response using the existing results. "
            + closing + contract + "\n" + final_decision_contract()
        ),
        "final_turns": 2,
        "context_reserve_tokens": 16384,
        "close_at_working_target": step_handoff or kind == "branch",
    }
