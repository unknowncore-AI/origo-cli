"""Tracer's own research map, retained with its existing publications.

Updates replace named threads; omitted threads remain available to read. This
memory is not the Navigator's research history or an input to Main agents.
"""
from copy import deepcopy
import json


def update(previous, authored, sources):
    if authored is None:
        return deepcopy(previous)
    if not isinstance(authored, dict):
        raise ValueError("memory must be an object")
    result = deepcopy(previous or {"overview": "", "focus": [], "threads": []})
    if "overview" in authored:
        if not isinstance(authored["overview"], str):
            raise ValueError("memory.overview must be text")
        result["overview"] = authored["overview"]
    threads = {thread["id"]: thread for thread in result["threads"]}
    entries = authored.get("threads", [])
    if not isinstance(entries, list):
        raise ValueError("memory.threads must be an array")
    seen = set()
    for entry in entries:
        if not isinstance(entry, dict) or any(not isinstance(entry.get(key), str)
                                              for key in ("id", "title", "text")):
            raise ValueError("Each memory thread needs id, title and text")
        ident = entry["id"]
        if not ident.strip() or ident in seen:
            raise ValueError("Memory thread IDs must be nonempty and unique")
        seen.add(ident)
        refs, links = entry.get("source_ids", []), entry.get("links", [])
        if not isinstance(refs, list) or any(not isinstance(ref, str) or ref not in sources for ref in refs):
            raise ValueError("Memory thread cites an unknown source")
        if not isinstance(links, list) or any(not isinstance(link, dict)
                or not isinstance(link.get("target"), str) or not isinstance(link.get("relation"), str)
                for link in links):
            raise ValueError("Memory links need target and relation text")
        threads[ident] = {key: entry[key] for key in ("id", "title", "text")}
        threads[ident].update(source_ids=list(dict.fromkeys(refs)),
                             links=[{key: link[key] for key in ("target", "relation")} for link in links])
    for thread in threads.values():
        for link in thread["links"]:
            if link["target"] not in threads:
                raise ValueError(f"Memory thread {thread['id']!r} links to unknown thread {link['target']!r}")
    focus = authored.get("focus", result["focus"])
    if not isinstance(focus, list) or any(not isinstance(ident, str) or ident not in threads for ident in focus):
        raise ValueError("memory.focus must name saved threads")
    result.update(threads=list(threads.values()), focus=list(dict.fromkeys(focus)))
    return result


def source_ids(memory):
    return {ref for thread in (memory or {}).get("threads", []) for ref in thread.get("source_ids", [])}


def rename_sources(memory, names):
    value = deepcopy(memory)
    if value:
        for thread in value.get("threads", []):
            thread["source_ids"] = [names[ref] for ref in thread.get("source_ids", [])]
    return value


def preview(memory):
    """A bounded entry into the map; originals remain in the frozen publication."""
    if not memory:
        return None
    threads = {thread["id"]: thread for thread in memory["threads"]}
    focus = memory["focus"] or list(threads)[-4:]
    selected = []
    for ident in focus[:4]:
        thread = threads[ident]
        selected.append({**thread, "text": thread["text"][:1800],
                         "excerpt": len(thread["text"]) > 1800,
                         "source_ids": thread["source_ids"][:8], "links": thread["links"][:8]})
    return {"overview": memory["overview"][:4000],
            "overview_excerpt": len(memory["overview"]) > 4000,
            "focus": memory["focus"][:4], "threads": selected,
            "thread_count": len(threads),
            "read": "research_read(action=memory, query=...) searches all threads; "
                    "node_id expands a thread. Omitted threads remain saved."}


def read(memory, *, node_id=None, query="", offset=0, limit=20):
    """Read this update's frozen memory, without selecting a newer publication."""
    value = memory or {"overview": "", "focus": [], "threads": []}
    if node_id:
        thread = next((thread for thread in value["threads"] if thread["id"] == node_id), None)
        if thread is None:
            raise KeyError(f"Unknown memory thread: {node_id}")
        text = json.dumps(thread, ensure_ascii=False)
        end = min(len(text), offset + limit)
        return {"node_id": node_id, "text": text[offset:end], "offset": offset,
                "next_offset": end if end < len(text) else None, "total_characters": len(text)}
    words = query.casefold().split()
    matching = [thread for thread in value["threads"]
                if all(word in (thread["title"] + " " + thread["text"]).casefold() for word in words)]
    end = min(len(matching), offset + limit)
    return {"overview": value["overview"][:4000], "focus": value["focus"][:4],
            "threads": [{"id": thread["id"], "title": thread["title"]} for thread in matching[offset:end]],
            "next_offset": end if end < len(matching) else None, "total": len(matching)}
