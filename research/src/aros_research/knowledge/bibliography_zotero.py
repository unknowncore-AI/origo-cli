"""Incremental Zotero API v3 pull into the shared bibliography owner."""
from __future__ import annotations

import base64
import json
import re
from urllib.error import HTTPError
from urllib.parse import quote, urlencode
from urllib.request import Request

from ..database import local_path
from ._storage import encoded, identity, normalize_scope, operation_lock, scope_filter
from .client import UniverseError
from ..network import open_request


class ZoteroClient:
    def __init__(self, *, api_key=None, base_url="https://api.zotero.org", timeout=30, gateway=None):
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key
        self.timeout = timeout
        self.gateway = gateway

    def get(self, path, query):
        headers = {"Zotero-API-Version": "3", "Accept": "application/json",
                   "User-Agent": "Agentic-Research-OS/0.1 (Knowledge bibliography)"}
        if self.api_key:
            headers["Zotero-API-Key"] = self.api_key
        request = Request(self.base_url + path + "?" + urlencode(query), headers=headers)
        try:
            with open_request(request, timeout=self.timeout, gateway=self.gateway) as response:
                content = response.read(16 * 1024 * 1024 + 1)
                if len(content) > 16 * 1024 * 1024:
                    raise UniverseError("provider_error", "Zotero page exceeds 16 MiB; use a smaller page limit")
                return {"data": json.loads(content), "version": int(response.headers["Last-Modified-Version"]),
                        "total": int(response.headers.get("Total-Results", "0")),
                        "has_more": bool(re.search(r';\s*rel="?next"?', response.headers.get("Link", "")))}
        except HTTPError as error:
            raise UniverseError("provider_error", f"Zotero returned HTTP {error.code}") from None


def _csl(item):
    data = item.get("data", {})
    if data.get("itemType") in {"attachment", "note", "annotation"}:
        return None
    csl = item.get("csljson")
    if isinstance(csl, str):
        csl = json.loads(csl)
    if isinstance(csl, list) and len(csl) == 1:
        csl = csl[0]
    if not isinstance(csl, dict):
        raise ValueError("Zotero did not return CSL data for this bibliographic item")
    return {"csl": csl, "source_key": item["key"], "fields": data}


def _connection_view(row):
    library = json.loads(row["library_json"])
    pending = row["target_version"] is not None or row["next_start"] > 0
    item = {"scope": json.loads(row["scope_json"]),
            **{name: library.get(name) for name in ("library_type", "library_id", "collection_key")},
            "library_version": row["version"], "next_start": row["next_start"] if pending else None,
            "has_more": pending}
    if library.get("credential_ref"):
        item["credential_ref"] = library["credential_ref"]
    return item


def connection(bibliography, *, scope, library_type, library_id, collection_key=None):
    """Exact owner lookup for the API's existing secret resolver."""
    library = {"library_type": library_type, "library_id": str(library_id), "collection_key": collection_key}
    row = bibliography.db.execute("SELECT * FROM knowledge_bibliography_zotero WHERE key=:key",
        {"key": identity([normalize_scope(scope), library])}).fetchone()
    return _connection_view(row) if row else None


def connections(bibliography, *, scope, cursor=None, limit=50):
    """Read saved library choices and page progress without contacting Zotero."""
    scope = normalize_scope(scope)
    if type(limit) is not int or not 1 <= limit <= 100:
        raise ValueError("Zotero connection page limit must be between 1 and 100")
    exact = bibliography.knowledge.exact_scope
    db = bibliography.db
    where, values = scope_filter(db.dialect, "scope_json", scope, exact_scope=exact)
    if cursor:
        try:
            saved_scope, saved_exact, last = json.loads(base64.urlsafe_b64decode(cursor + "=" * (-len(cursor) % 4)))
        except (TypeError, ValueError):
            raise ValueError("Invalid Zotero connection cursor") from None
        if saved_scope != scope or saved_exact != exact or not isinstance(last, str):
            raise ValueError("Zotero connection cursor belongs to a different scope")
        where += " AND key>:after"
        values["after"] = last
    rows = db.execute(f"""SELECT key,scope_json,library_json,version,next_start,target_version
        FROM knowledge_bibliography_zotero WHERE {where} ORDER BY key LIMIT :limit""",
        {**values, "limit": limit + 1}).fetchall()
    items = [_connection_view(row) for row in rows[:limit]]
    next_cursor = (base64.urlsafe_b64encode(encoded([scope, exact, rows[limit - 1]["key"]]).encode()).decode().rstrip("=")
                   if len(rows) > limit else None)
    return {"items": items, "next_cursor": next_cursor}


def sync(bibliography, *, scope, command_id, library_type, library_id, collection_key=None,
         api_key=None, credential_ref=None, limit=100, client=None):
    scope = normalize_scope(scope)
    if library_type not in {"user", "group"} or not str(library_id).isdigit():
        raise ValueError("Zotero needs library_type=user|group and a numeric library_id")
    if collection_key and not re.fullmatch(r"[A-Za-z0-9]{8}", collection_key):
        raise ValueError("Zotero collection_key must be an eight-character key")
    if type(limit) is not int or not 1 <= limit <= 100:
        raise ValueError("Zotero page limit must be between 1 and 100")
    if credential_ref is not None and not isinstance(credential_ref, str):
        raise ValueError("credential_ref must be a string; an empty string clears the saved reference")
    library = {"library_type": library_type, "library_id": str(library_id), "collection_key": collection_key}
    key = identity([scope, library])
    root = f"/{'users' if library_type == 'user' else 'groups'}/{library_id}"
    path = root + ("/collections/" + quote(collection_key) if collection_key else "") + "/items/top"
    db = bibliography.db
    directory = local_path(bibliography.knowledge.state_path).with_suffix(".bibliography")
    client = client or ZoteroClient(api_key=api_key, gateway=bibliography.knowledge.gateway)
    with operation_lock(bibliography.knowledge.state_path, directory / ("zotero-" + key + ".lock"),
                        "knowledge-zotero", key) as check:
        request = {"action": "zotero", **library, "limit": limit}
        if credential_ref is not None:
            request["credential_ref"] = credential_ref
        with db.transaction(write=True, owner=("knowledge-zotero", key)):
            command_key, command = bibliography._command(scope, command_id, request)
            if command and command["result_json"]:
                return json.loads(command["result_json"])
            db.execute("""INSERT INTO knowledge_bibliography_zotero(key,scope_json,library_json)
                VALUES(:key,:scope,:library) ON CONFLICT(key) DO NOTHING""",
                {"key": key, "scope": encoded(scope), "library": encoded(library)})
            if credential_ref is not None:
                saved = {**library, **({"credential_ref": credential_ref} if credential_ref else {})}
                db.execute("UPDATE knowledge_bibliography_zotero SET library_json=:library WHERE key=:key",
                           {"key": key, "library": encoded(saved)})
        state = db.execute("SELECT * FROM knowledge_bibliography_zotero WHERE key=:key", {"key": key}).fetchone()
        plan = json.loads(command["plan_json"]) if command and command["plan_json"] else {
            "since": state["version"], "start": state["next_start"], "target": state["target_version"]}
        if "page" not in plan:
            page = client.get(path, {"format": "json", "include": "data,csljson", "since": plan["since"],
                "start": plan["start"], "limit": limit, "sort": "dateAdded", "direction": "asc", "includeTrashed": 1})
            if not isinstance(page["data"], list):
                raise UniverseError("provider_error", "Zotero returned a non-list item page")
            plan["page"] = page
            if not page["has_more"]:
                plan["deleted"] = client.get(root + "/deleted", {"since": plan["since"]})
            check()
            db.execute("UPDATE knowledge_bibliography_commands SET plan_json=:plan WHERE key=:key",
                       {"key": command_key, "plan": encoded(plan)})
        page = plan["page"]
        deleted_items = plan.get("deleted", {}).get("data", {}).get("items", [])
        source = bibliography.universe.publish(command_id="bibliography-zotero:" + command_key,
            scope=scope, kind="bibliography_import", title=f"Zotero {library_type} {library_id}",
            text=encoded({**library, "version": page["version"], "items": page["data"],
                          "deleted": plan.get("deleted", {}).get("data", {})}),
            media_type="application/json", metadata={"source": "zotero", **library}) if page["data"] or deleted_items else None
        items, issues, imported, reused, removed = [], [], 0, 0, 0
        failed = False
        for index, item in enumerate(page["data"]):
            try:
                record = _csl(item)
                if record is None:
                    continue
                entry, created, conflicts = bibliography._import_record(scope=scope,
                    command_id=command_id + ":item:" + item["key"], record=record, source=source["ref"],
                    source_name=f"Zotero {library_type} {library_id}", format="zotero",
                    external_identity=f"zotero:{library_type}:{library_id}:{item['key']}",
                    source_version=item["version"], source_deleted=bool(item.get("data", {}).get("deleted")))
                items.append(entry)
                imported += int(created)
                reused += int(not created)
                issues.extend({"index": index, "message": message} for message in conflicts)
            except (ValueError, UniverseError) as error:
                failed = True
                issues.append({"index": index, "message": str(error)})
        target = plan["target"] if plan["target"] is not None else page["version"]
        changed = target != page["version"] or (plan.get("deleted") and plan["deleted"]["version"] != page["version"])
        if not changed and plan.get("deleted"):
            for item_key in plan["deleted"]["data"].get("items", []):
                external = f"zotero:{library_type}:{library_id}:{item_key}"
                binding = bibliography._existing(scope, {"external": external})
                if binding is None:
                    continue
                current = bibliography._latest(binding["object_id"], scope,
                    json.loads(binding["ref_json"])["origin"] if binding["ref_json"] else None)
                if current is None:
                    continue
                entry, _, _ = bibliography._import_record(scope=scope,
                    command_id=command_id + ":deleted:" + item_key,
                    record={"csl": current["csl"], "source_key": item_key, "fields": {"deleted": True}},
                    source=source["ref"], source_name=f"Zotero {library_type} {library_id}", format="zotero",
                    external_identity=external, source_version=page["version"], source_deleted=True)
                items.append(entry)
                removed += 1
        # A page with a saving error remains the next page. Independent entries
        # already published are retained and reuse their external identity.
        if changed:
            next_start, next_target, version, has_more = 0, None, plan["since"], True
        elif failed:
            next_start, next_target, version, has_more = plan["start"], target, plan["since"], True
        elif page["has_more"]:
            next_start, next_target, version, has_more = plan["start"] + len(page["data"]), target, plan["since"], True
        else:
            next_start, next_target, version, has_more = 0, None, page["version"], False
        result = {**library, "source_ref": source["ref"] if source else None, "items": items, "imported": imported, "reused": reused,
            "removed": removed, "issues": issues, "library_version": version,
            "next_start": next_start if has_more else None, "has_more": has_more}
        check()
        with db.transaction(write=True, owner=("knowledge-zotero", key)):
            db.execute("""UPDATE knowledge_bibliography_zotero
                SET version=:version,next_start=:start,target_version=:target WHERE key=:key""",
                {"key": key, "version": version, "start": next_start, "target": next_target})
            db.execute("UPDATE knowledge_bibliography_commands SET result_json=:result,plan_json=NULL WHERE key=:key",
                       {"key": command_key, "result": encoded(result)})
        return result
