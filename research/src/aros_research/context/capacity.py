"""Request output limits and observed reserves, independent of working targets."""

INITIAL_INPUT_TARGET = 90000


def _positive(value):
    return value if type(value) is int and value > 0 else None


def output_limit(model):
    provider = model.get("provider")
    paths = {
        "openai_responses": [("max_output_tokens",)],
        "azure_responses": [("max_output_tokens",)],
        "anthropic": [("max_tokens",)],
        "cohere": [("max_tokens",)],
        "gemini": [("generationConfig", "maxOutputTokens")],
        "vertex_gemini": [("generationConfig", "maxOutputTokens")],
        "bedrock_converse": [("inferenceConfig", "maxTokens")],
        "ollama": [("options", "num_predict")],
    }.get(provider, [("max_completion_tokens",), ("max_tokens",)])
    for path in paths:
        value = model.get("extra_body", {})
        for key in path:
            if not isinstance(value, dict) or key not in value:
                break
            value = value[key]
        else:
            # A present native value overrides common configuration, including
            # null/sentinel values that do not declare a positive output cap.
            return _positive(value)
    common = model.get("max_output_tokens")
    if common is not None:
        return _positive(common)
    if provider == "anthropic":
        return (model.get("capabilities") or {}).get("max_output_tokens") or 4096
    return None


def output_reserve(model, *, observed_output=None):
    limit = output_limit(model)
    if limit is not None:
        return limit, "request_output_limit"
    if observed_output is not None:
        if type(observed_output) is not int or observed_output < 0:
            raise ValueError("Observed output must be a nonnegative token count")
        return observed_output, "observed_output"
    return None, "unknown"


def input_limit(model, policy=None, *, observed_output=None):
    window = model.get("context_window")
    if window is not None and (type(window) is not int or window <= 0):
        raise ValueError("Known model context window must be positive tokens")
    reserve, _ = output_reserve(model, observed_output=observed_output)
    capacity = max(0, window - (reserve or 0)) if window is not None else None
    target = (policy or {}).get("target_input_tokens")
    values = [value for value in (capacity, target) if value is not None]
    return min(values) if values else None, reserve


def initial_input_limit(model, context_policy, finalization):
    limit, _ = input_limit(model, context_policy)
    closing = (max(0, limit - finalization["context_reserve_tokens"])
               if limit is not None else None)
    initial = (min(INITIAL_INPUT_TARGET, closing // 2)
               if closing is not None else INITIAL_INPUT_TARGET)
    return initial, closing
