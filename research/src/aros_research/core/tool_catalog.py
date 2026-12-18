"""Bind default Main capabilities at context creation, retaining frozen Runs."""
from copy import deepcopy

from aros_research.spirit.communication import ACTIVE_TOOL, SESSION_TOOL
from .store import encode


def main_tools(tools):
    owned = {tool["name"]: tool for tool in (ACTIVE_TOOL, SESSION_TOOL)}
    catalog = [deepcopy(owned.get(tool["name"], tool)) for tool in tools if tool["name"] != "ask"]
    for tool in (ACTIVE_TOOL, SESSION_TOOL):
        if not any(item["name"] == tool["name"] for item in catalog):
            catalog.append(deepcopy(tool))
    return catalog


def refresh(service, session_id):
    if service.tool_catalog is None:
        return
    selection = """SELECT s.tools FROM research_sessions s JOIN research_default_tools d ON d.session_id=s.id
        WHERE s.id=:session"""
    parameters = {"session": session_id}
    current = service.store.one(selection, parameters)
    if current is None:
        return
    catalog = main_tools(service.tool_catalog())
    encoded = encode(catalog)
    if current["tools"] == encoded:
        return
    with service.store.transaction(session_id):
        current = service.store.one(selection, parameters)
        if current is None or current["tools"] == encoded:
            return
        changed = service.db.execute("UPDATE research_sessions SET tools=:tools WHERE id=:id AND tools!=:tools",
                                     {"tools": encoded, "id": session_id}).rowcount
        if changed:
            service.store.event(session_id, "tool_catalog_updated", {"tools": [tool["name"] for tool in catalog]})
