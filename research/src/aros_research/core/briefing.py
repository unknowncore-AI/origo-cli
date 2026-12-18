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
