"""Disposable Memory files projected from the published Progress owner."""
import json

from aros_research.core.store import encode
from .document import public


def markdown(landscape):
    parts = ["# Progress", landscape["summary"]]
    if landscape["focus"]:
        parts.extend(["## Current Focus", landscape["focus"]])
    for phase in landscape["phases"]:
        parts.extend(["## " + phase["title"], phase["summary"]])
        for item in phase["items"]:
            refs = ", ".join(item["source_ids"])
            parts.append(f"- [{item['status']}] {item['text']}" + (f" ({refs})" if refs else ""))
    if landscape["next"]:
        parts.extend(["## Next", "\n".join("- " + text for text in landscape["next"])])
    if landscape["sources"]:
        parts.extend(["## Sources", "```json\n" + json.dumps(landscape["sources"], ensure_ascii=False, indent=2) + "\n```"])
    return "\n\n".join(parts) + "\n"


def render(service, progress_job_id, target_session_id):
    job = service.store.require("research_progress_jobs", progress_job_id)
    if job["session_id"] != target_session_id or job["state"] != "published":
        raise ValueError("Progress files require a published job from this Session")
    session = service.store.require("research_sessions", target_session_id)
    root = session["session_directory"]
    if not root:
        raise ValueError("Progress target has no declared Session directory")
    owner = service.store.one("SELECT * FROM research_progress_state WHERE session_id=:session",
                              {"session": target_session_id})
    current = service.store.require("research_progress_jobs", owner["published_job_id"])
    yield f"{root}/memory/progress/revision-{job['base_revision'] + 1:06d}.json", encode({
        "revision": job["base_revision"] + 1, "through_event": job["through_event"],
        "run_id": job["run_id"], "updated_at": job["finished_at"], "landscape": json.loads(job["landscape"])})
    # A delayed older export may archive its version, but cannot rewind the
    # current Memory projection after a newer publication.
    landscape = json.loads(current["landscape"])
    yield f"{root}/memory/Progress.md", markdown(public(landscape))
    if landscape.get("memory"):
        memory = landscape["memory"]
        parts = ["# Tracer", memory["overview"]]
        names = {item["id"]: item["title"] for item in memory["threads"]}
        for thread in memory["threads"]:
            parts.extend(["## " + thread["title"], thread["text"]])
            if thread["links"]:
                parts.append("\n".join(f"- {names.get(link['target'], link['target'])}: {link['relation']}"
                                       for link in thread["links"]))
        yield f"{root}/memory/Tracer.md", "\n\n".join(parts) + "\n"
        yield f"{root}/memory/tracer/graph.json", encode(memory)
