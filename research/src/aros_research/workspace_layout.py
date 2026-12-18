"""Default Session directories, preserving explicitly assigned project layouts."""
from pathlib import PurePosixPath
import posixpath
from urllib.parse import quote, unquote


WORKSPACE_DIRECTORIES = ("briefing", "resources")
SESSION_AREAS = ("workspace", "deliverables", "trace", "memory", "scaling")


def tool_location(path):
    """Address a registered user-root path without applying a Run's cwd twice."""
    if path.startswith("workspace:///"):
        return path
    return "workspace:///" + quote(path, safe="/")


def _session_locations(working_directory, session_root, session_id):
    locations = {"working_directory": working_directory, "workspace": working_directory,
                 "briefing": (PurePosixPath(working_directory) / "briefing").as_posix(),
                 "resources": (PurePosixPath(working_directory) / "resources").as_posix()}
    if session_root:
        locations["session"] = session_root
        locations.update({name: session_root + "/" + name for name in SESSION_AREAS})
        locations["workspace"] = working_directory
    elif session_id:
        locations.update({name: support_directory(session_id, name) for name in ("memory", "scaling", "trace")})
    return locations


def context_locations(working_directory, session_root, *, session_id=None):
    """Retained URI addresses for product APIs and previously saved references."""
    return {key: tool_location(path) for key, path in _session_locations(working_directory, session_root, session_id).items()}


def model_location(path, working_directory="."):
    """A normal file path from this Run's cwd, not a tool-specific URI."""
    def root_relative(value):
        return unquote(value[len("workspace:///"):]) if value.startswith("workspace:///") else value
    return posixpath.relpath(root_relative(path), root_relative(working_directory))


def model_locations(working_directory, session_root=None, *, session_id=None, current_directory=None):
    locations = _session_locations(working_directory, session_root, session_id)
    roots = {"research_root": ".", "sessions": "Sessions", "knowledge": "Knowledge",
             "universe": "Universe", "system": "System", "skills": "System/skills",
             "mcp": "System/mcp", "plugins": "System/plugins", "env": "System/env",
             "connections": "System/connections/README.md",
             "universe_guide": "Universe/README.md", "universe_buffer": "Universe/buffer",
             "universe_filter": "Universe/filter", "universe_topics": "Universe/topics",
             "universe_dreaming": "Universe/dreaming"}
    base = working_directory if current_directory is None else current_directory
    return {key: model_location(path, base) for key, path in {**roots, **locations}.items()}


def support_directory(session_id, kind, *, session_root=None):
    if kind not in {"memory", "scaling", "trace"}:
        raise ValueError("Select the memory, scaling or trace area")
    from .core.store import validate_session_id
    return (session_root or "Sessions/" + validate_session_id(session_id)).rstrip("/") + "/" + kind


def session_directory(session_id, working_directory):
    directory = f"Sessions/{session_id}"
    return directory if working_directory == directory + "/workspace" else None


def initial_directories(working_directory, session_root):
    directories = [working_directory, (PurePosixPath(working_directory) / "resources").as_posix()]
    if session_root:
        if working_directory == session_root + "/workspace":
            directories.extend(f"{working_directory}/{name}" for name in WORKSPACE_DIRECTORIES if name != "resources")
        directories.extend(session_root + "/" + name for name in SESSION_AREAS if name != "workspace")
    return directories
