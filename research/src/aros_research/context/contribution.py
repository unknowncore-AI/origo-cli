from .capacity import output_limit


def closing_policy(model):
    reserve = min(16384, output_limit(model) or 16384)
    if model.get("context_window"):
        reserve = min(reserve, max(1, model["context_window"] // 8))
    return {
        "last_work_instructions": (
            "Finish the current reading or computation using the retained results. "
            "Use one final tool batch only if it is needed to make the contribution usable, "
            "then return the findings, their conditions, source references and unresolved questions."
        ),
        "final_response_instructions": (
            "Return your contribution now without further tool calls. Explain what the retained work establishes "
            "and what remains unresolved, with references to the original sources and useful saved files. "
            "A partial contribution is useful; do not claim the broader research goal is complete."
        ),
        "final_turns": 2,
        "context_reserve_tokens": reserve,
        "close_at_working_target": False,
    }
