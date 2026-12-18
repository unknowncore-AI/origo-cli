"""Core's authored handoff contract for the Harness closing phase."""
from aros_research.context.meta_trace import handoff_instructions
from aros_research.spirit.communication import final_decision_contract


def policy():
    return {
        "last_work_instructions": (
            "This is the final working turn of the current research Step. Finish the current "
            "causal chain with at most one coherent tool batch if needed, using the saved "
            "work and completed tool results. Do not open a new line of work or repeat "
            "completed operations. If no tool work remains, return the complete Meta-Trace "
            "JSON now; otherwise return it after this batch. Closing this Step does not "
            "establish completion of the research goal. Preserve unfinished work and "
            "hand over the research responsibility through Research-Relay; Spirit selects the next role and phase. "
            'Use active(mode="decision_request") during this working turn if a consequential human choice is needed.'
        ),
        "final_response_instructions": (
            "Finalize the current response now. Normally return one complete Meta-Trace JSON "
            "as your final response. Do not call tools or merely write the JSON to a file. "
            "Unfinished research requires a working state and a meaningful handoff.\n"
            + handoff_instructions() + "\n" + final_decision_contract()
        ),
        "final_turns": 2,
        "context_reserve_tokens": 16384,
        "close_at_working_target": True,
    }
