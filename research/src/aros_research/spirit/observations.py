"""Research observations for another Main, distinct from native replay data."""
from copy import deepcopy

SCHEMA = "research-observations.v1"


def _asset(source):
    return {key: deepcopy(value) for key, value in source.items()
            if key != "uri" or not str(value).startswith("data:")}


def model_asset(source):
    return {key: value for key, value in _asset(source).items()
            if key not in {"asset_id", "sha256", "size_bytes"}}


def _content(blocks, reference, *, omitted_index=None):
    result = []
    for index, block in enumerate(blocks):
        if index == omitted_index:
            continue
        if block.get("type") == "text":
            result.append(deepcopy(block))
            continue
        item = {"type": "source_reference", "content_type": block.get("type"),
                "native_ref": {**reference, "content_index": index}}
        if "source" in block:
            item["source"] = _asset(block["source"])
        if "provider" in block:
            item["provider"] = block["provider"]
        result.append(item)
    return result


def project(observations, *, include_runtime=False):
    """Keep all authored text and tool evidence; reference retained media/native data.

    A source tool's arguments and text results retain its file paths and output
    references. Provider replay fields never become user-authored research text.
    Typed runtime instructions and appended usage belong to their native Run,
    not another Run's research evidence. Explicit source inspection may include
    them. The source Run and its native messages are not modified.
    """
    if observations.get("schema") == SCHEMA:
        return deepcopy(observations)
    result = {key: deepcopy(value) for key, value in observations.items() if key not in {"messages", "result"}}
    reference = {key: observations[key] for key in ("run_id", "revision") if key in observations}
    result.update(schema=SCHEMA, native_ref=reference,
                  retained_content="Media and provider-native content remain in the source Run. "
                                   "Use the source tool's file/output references to read them when needed.")
    result["messages"] = []
    for original in observations.get("messages", []):
        extensions = original.get("provider_extensions", {})
        if (not include_runtime and original.get("role") == "user"
                and extensions.get("aros", {}).get("observation") in {"output_continuation", "run_finalization"}):
            continue
        usage_index = extensions.get("_aros_runtime_usage", {}).get("content_index")
        message = {key: deepcopy(value) for key, value in original.items()
                   if key not in {"provider_extensions", "content", "tool_calls"}}
        message["content"] = _content(original.get("content", []),
            {**reference, "message_id": original["message_id"]},
            omitted_index=usage_index if not include_runtime and type(usage_index) is int else None)
        error = extensions.get("is_error")
        if original.get("role") == "tool" and type(error) is bool:
            message.setdefault("is_error", error)
        if "tool_calls" in original:
            message["tool_calls"] = [{key: deepcopy(value) for key, value in call.items()
                                      if key != "provider_extensions"} for call in original["tool_calls"]]
        result["messages"].append(message)
    final = observations.get("result")
    if final is not None:
        result["result"] = {key: deepcopy(value) for key, value in final.items() if key not in {"content", "assets"}}
        result["result"]["content"] = _content(final.get("content", []), {**reference, "record": "result"})
        result["result"]["assets"] = [_asset(asset) for asset in final.get("assets", [])]
    return result


def model_messages(observations, *, read_refs, include_runtime=False):
    """Quote research evidence without native identities or replay bookkeeping.

    read_refs follows the original observations.messages order, before runtime
    annotations are filtered. Durable projections keep their original IDs for coverage and source reads.
    This separate view uses local tool labels; authored text and tool arguments
    are never searched or rewritten to remove ID-looking scientific content.
    """
    result, calls = [], {}
    refs = {message["message_id"]: ref for message, ref in zip(observations["messages"], read_refs, strict=True)}

    def call_label(identifier):
        if identifier not in calls:
            calls[identifier] = "call-" + str(len(calls) + 1)
        return calls[identifier]

    for original in project(observations, include_runtime=include_runtime)["messages"]:
        ref = refs[original["message_id"]]
        item = {"role": original["role"], "content": []}
        for block in original.get("content", []):
            if block.get("type") != "source_reference":
                item["content"].append(deepcopy(block))
                continue
            content = {"type": "source_reference", "content_type": block["content_type"],
                       "read_ref": {**ref, "content_index": block["native_ref"]["content_index"]}}
            if "source" in block:
                content["source"] = model_asset(block["source"])
            item["content"].append(content)
            item["read_ref"] = deepcopy(ref)
        if original.get("tool_calls"):
            item["tool_calls"] = [
                {"tool_call_id": call_label(call["tool_call_id"]), "name": call["name"],
                 "arguments": deepcopy(call.get("arguments", {}))}
                for call in original["tool_calls"]]
        if original.get("tool_call_id"):
            item["tool_call_id"] = call_label(original["tool_call_id"])
        if "is_error" in original:
            item["is_error"] = original["is_error"]
        result.append(item)
    return result
