from functools import lru_cache
from importlib.resources import files
from pathlib import Path
import re


def issue(text):
    """Reject a multi-page or code response, not the length of an explanation."""
    titles = re.findall(r"(?m)^#\s+(.+)$", text)
    if len(titles) > 1:
        return "Use one title for this Step and section headings for its research account."
    if re.search(r"(?m)^\s*(?:`{3,}|~{3,})", text):
        return "Return the research account as readable Markdown, not a code block."
    return None


@lru_cache(maxsize=1)
def prompt():
    references = files("aros_extensions").joinpath("bundled/skills/research-writing/references")
    return "\n\n".join([
        Path(__file__).with_name("explanation_prompt.md").read_text(encoding="utf-8"),
        references.joinpath("step-slides.md").read_text(encoding="utf-8"),
        references.joinpath("step-slide-examples.md").read_text(encoding="utf-8"),
    ])
