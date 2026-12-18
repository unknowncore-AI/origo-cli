from copy import deepcopy
import json

from .spirit.observations import model_messages
from .ttcs._runs import encode
from .ttcs.materials import iter_pack


def source_reading(record):
    selected = {item["message_id"] for source in record["selected_sources"] for item in source["messages"]}
    messages, refs = [], []
    for index, message in enumerate(record["snapshot"]["messages"], start=1):
        if message["message_id"] in selected:
            messages.append(message)
            refs.append({"kind": "native_observation", "source_index": index})
    return encode(model_messages({"messages": messages}, read_refs=refs)), refs


def fragment_spec(spec, partition, text, items, *, index):
    result = {key: deepcopy(value) for key, value in spec.items() if key != "messages"}
    if index:
        result["run_id"] = partition["run_prefix"] + ":" + str(index)
    body = {**partition["body"], "previous_memory": partition["memory"],
            "source_fragments": [{"character_range": [item["start"], item["end"]],
                                  "text": text[item["start"]:item["end"]]} for item in items],
            "source_format": "Consecutive excerpts of the original research messages in JSON. "
                             "An excerpt may begin or end within a message. Integrate it with the previous memory; "
                             "later excerpts continue the same source reading."}
    result["messages"] = [deepcopy(spec["messages"][0]),
        {"message_id": result["run_id"] + ":sources", "role": "user",
         "content": [{"type": "text", "text": encode(body)}], "tool_calls": [], "provider_extensions": {}}]
    result["messages"][0]["message_id"] = result["run_id"] + ":system"
    return result


def bounded(spec, partition, text, items, fits, index):
    size = sum(item["end"] - item["start"] for item in items)
    maximum = partition.get("max_source_chars")
    return ((maximum is None or size <= maximum)
            and fits(fragment_spec(spec, partition, text, items, index=index)))


def next_reading(partition, spec, text, start, fits):
    active = next(iter_pack([{"start": start, "end": len(text)}],
        lambda item: {"text": text[item["start"]:item["end"]]},
        lambda items: bounded(spec, partition, text, items, fits, partition["index"])))
    end = active[-1]["end"]
    partition.update(active=active, remaining=[[{"start": end, "end": len(text)}]] if end < len(text) else [])
    return partition, fragment_spec(spec, partition, text, active, index=partition["index"])


def begin(record, spec, limit, fits, *, max_source_chars=None, index=0):
    from .source_tools import arguments
    text, refs = source_reading(record)
    body = json.loads(spec["messages"][1]["content"][0]["text"])
    body.pop("source_messages")
    body.pop("previous_memory")
    for ref in refs:
        read = arguments({"action": "read", "ref": ref}, spec["tools"])
        if read not in body["source_reads"]:
            body["source_reads"].append(read)
    partition = {"run_prefix": spec["run_id"], "body": body, "memory": record["memory"]["text"],
                 "input_limit": limit, "index": index, "completed": [], "max_source_chars": max_source_chars}
    return next_reading(partition, spec, text, 0, fits)


def advance(record, spec, memory, fits):
    partition = deepcopy(record["source_partition"])
    partition["memory"] = memory
    partition["completed"].extend(partition["active"])
    partition["index"] += 1
    if not partition["remaining"]:
        return partition, None
    text, _ = source_reading(record)
    return next_reading(partition, spec, text, partition["remaining"][0][0]["start"], fits)


def repartition(record, spec, limit, fits):
    from .ttcs.materials import MaterialError
    text, _ = source_reading(record)
    if not record.get("source_partition"):
        return begin(record, spec, limit, fits, max_source_chars=max(1, len(text) // 2), index=1)
    partition = deepcopy(record["source_partition"])
    size = sum(item["end"] - item["start"] for item in partition["active"]) // 2
    if not size:
        raise MaterialError("The required context leaves no room for even one source character")
    partition["index"] += 1
    partition["max_source_chars"] = size
    partition["input_limit"] = limit
    return next_reading(partition, spec, text, partition["active"][0]["start"], fits)
