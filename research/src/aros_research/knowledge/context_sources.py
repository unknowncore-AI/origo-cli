from copy import deepcopy
import json

from ..continuation import same_message


def recovery_sources(snapshot):
    saved = {message["message_id"]: message for message in snapshot["spec"]["messages"]}
    derived, retained = [], []
    for message in snapshot["messages"]:
        identifier = message["message_id"]
        frozen = saved.get(identifier)
        if frozen is None or frozen["role"] != "user" or not same_message(message, frozen):
            continue
        content = frozen["content"]
        if not content or content[0].get("type") != "text":
            continue
        text = content[0]["text"]
        introduction = ""
        continuation = identifier.startswith(("knowledge-continue:", "knowledge-stage-continue:")) and identifier.endswith(":source")
        if continuation:
            introduction, separator, text = text.partition("\n")
            if not separator:
                continue
            introduction += separator
        try:
            body = json.loads(text)
        except (ValueError, TypeError):
            continue
        if not isinstance(body, dict):
            continue
        projection = None
        if (identifier.endswith(":question") and identifier.removesuffix(":question") + ":role" in saved
                and isinstance(body.get("question"), str)
                and any(block.get("type") == "text" for block in content[1:])):
            projection = {**deepcopy(frozen), "content": deepcopy([
                content[0], *(block for block in content[1:] if block.get("type") != "text")])}
        elif continuation and isinstance(body.get("source_run_id"), str):
            fields = {"unfinished_observations", "previous_result"}
            if any(body.get(field) for field in fields):
                projection = deepcopy(frozen)
                projection["content"][0]["text"] = introduction + json.dumps(
                    {key: value for key, value in body.items() if key not in fields}, ensure_ascii=False)
        if projection is not None:
            derived.append(identifier)
            retained.append(projection)
    return derived, retained
