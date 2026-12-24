"""Initial human attachments addressed within the Session's authoritative cwd."""
from pathlib import PurePosixPath
import re

from aros_research.workspace_layout import tool_location


def normalize_files(files):
    if files is None:
        return []
    if not isinstance(files, list):
        raise ValueError("briefing_files must be a list of relative file paths")
    normalized = []
    for value in files:
        if not isinstance(value, str) or not value or "\\" in value or "\0" in value:
            raise ValueError("briefing_files must contain relative file paths")
        path = PurePosixPath(value)
        if path.is_absolute() or not path.parts or ".." in path.parts or value.endswith("/"):
            raise ValueError("briefing_files must remain inside the Session briefing directory")
        normalized.append(path.as_posix())
    return normalized


def normalize_sha256(files, digests):
    if not isinstance(digests, dict) or len(digests) != len(files) or digests.keys() != set(files):
        raise ValueError("briefing_sha256 must match each path in briefing_files exactly once")
    if any(not isinstance(value, str) or not re.fullmatch(r"[0-9a-f]{64}", value) for value in digests.values()):
        raise ValueError("briefing_sha256 values must be 64 lowercase hexadecimal characters")
    return dict(digests)


def normalize_references(locations):
    if locations is None:
        return []
    if not isinstance(locations, list) or any(
        not isinstance(path, str) or not path.strip() or any(c in path for c in "\0\r\n")
        for path in locations
    ):
        raise ValueError("briefing_references must be a list of single-line locations")
    return list(dict.fromkeys(locations))


def reference_text(references):
    return "## Research materials\n\n" + "\n".join(f"- {path}" for path in references)


def initial_message(goal, references):
    blocks = [{"type": "text", "text": goal}]
    if references:
        blocks.append({"type": "text", "text": reference_text(references)})
    return blocks


def initial_goal(goal, working_directory, files):
    if not files:
        return goal
    root = PurePosixPath(working_directory) / "briefing"
    links = []
    for path in files:
        label = re.sub(r"[\r\n]+", " ", path)
        label = re.sub(r"[\\\[\]`*_<>~$|]", lambda match: "\\" + match.group(), label)
        links.append(f"- [{label}]({tool_location((root / path).as_posix())})")
    return (goal + "\n\n" if goal.strip() else "") + "\n".join(links)
