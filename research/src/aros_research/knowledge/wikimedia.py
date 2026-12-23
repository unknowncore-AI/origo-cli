"""Wikimedia discovery and revision-preserving views over retained API JSON.

This adapter owns no storage. Acquisition retains the response bytes in Universe,
and the ordinary parser supplies bounded views and continuation cursors.
"""
from __future__ import annotations

from email.message import Message
import json
from pathlib import Path
import re
from urllib.parse import parse_qs, quote, unquote, urlencode, urljoin, urlsplit
from urllib.request import Request

from .download import DownloadError, fetch_url, normalize_url


PROVIDERS = {"wikipedia", "wikidata"}
MIME_TYPES = {kind: f"application/vnd.aros.{kind}+json" for kind in PROVIDERS}
USER_AGENT = "Qiushi-Engine-CLI/0.1 (https://github.com/unknowncore-AI/qiushi-engine-cli)"
_LANGUAGE = re.compile(r"[a-z][a-z0-9-]{0,31}\Z")
_ENTITY = re.compile(r"[QP][1-9][0-9]*\Z")
_WIKIPEDIA = re.compile(r"([a-z][a-z0-9-]*)\.(?:m\.)?wikipedia\.org\Z")


class APIError(ValueError):
    def __init__(self, code):
        self.code = code
        super().__init__("Wikimedia API returned " + code)


def source_language(language="", endpoint=""):
    match = _WIKIPEDIA.fullmatch(urlsplit(endpoint).hostname or "")
    if match:
        if language and language != match[1]:
            raise ValueError("Wikipedia language differs from its endpoint")
        language = match[1]
    language = language or "en"
    if not isinstance(language, str) or not _LANGUAGE.fullmatch(language):
        raise ValueError("Wikimedia language must be a language code such as en or zh")
    return language


def search_request(provider, query, limit, headers):
    params = {"format": "json", "formatversion": 2, "maxlag": 5}
    if provider.kind == "wikipedia":
        params.update(action="query", list="search", srsearch=query, srnamespace=0,
                      srlimit=limit, srprop="snippet|timestamp")
    else:
        params.update(action="wbsearchentities", search=query, language=provider.language,
                      uselang=provider.language, type="item", limit=limit)
    return Request(provider.endpoint + "?" + urlencode(params),
                   headers={**headers, "User-Agent": USER_AGENT})


def _payload(payload):
    if not isinstance(payload, dict):
        raise ValueError("Expected a Wikimedia API object")
    if payload.get("error"):
        error = payload["error"]
        code = error.get("code", "unknown") if isinstance(error, dict) else "unknown"
        raise APIError(str(code)[:100])
    return payload


def _positive(value):
    if isinstance(value, bool) or not str(value).isdigit() or int(value) <= 0:
        raise ValueError("Expected a positive Wikimedia identifier")
    return int(value)


def _entity(value):
    if not isinstance(value, str) or not _ENTITY.fullmatch(value):
        raise ValueError("Expected a Wikidata item or property identifier")
    return value


def search_rows(kind, payload, language):
    payload = _payload(payload)
    query = payload.get("query")
    records = (query.get("search") if isinstance(query, dict) else None) if kind == "wikipedia" else payload.get("search")
    if not isinstance(records, list):
        raise ValueError("Expected Wikimedia search results")
    rows = []
    for item in records:
        try:
            if kind == "wikipedia":
                title = item["title"]
                if not isinstance(title, str) or not title:
                    raise ValueError("Missing Wikipedia title")
                metadata = {"provider": kind, "language": language, "page_id": _positive(item["pageid"])}
                rows.append({"title": title, "url": f"https://{language}.wikipedia.org/wiki/" + quote(title.replace(" ", "_"), safe=""),
                             "snippet": item.get("snippet", ""), "object_type": "encyclopedia_article",
                             "source_metadata": metadata})
            else:
                entity_id = _entity(item["id"])
                matched_language = (item.get("match") or {}).get("language")
                rows.append({"title": item.get("label") or entity_id,
                             "url": "https://www.wikidata.org/wiki/" + entity_id + "?" + urlencode({"uselang": language}),
                             "snippet": item.get("description", ""), "object_type": "structured_entity",
                             "source_metadata": {"provider": kind, "language": language, "entity_id": entity_id,
                                                 **({"matched_language": matched_language} if isinstance(matched_language, str) and _LANGUAGE.fullmatch(matched_language) else {})}})
        except (KeyError, TypeError, ValueError, AttributeError):
            rows.append(None)
    return rows


def source_request(url):
    """Describe supported public article/entity URLs; ordinary URLs return None."""
    parts = urlsplit(normalize_url(url))
    host = (parts.hostname or "").lower()
    query = parse_qs(parts.query)
    path = unquote(parts.path)
    wiki = _WIKIPEDIA.fullmatch(host)
    if wiki:
        language = source_language(wiki[1])
        title, revision = None, query.get("oldid", [None])[0]
        if path.startswith("/wiki/Special:PermanentLink/"):
            revision = path.rsplit("/", 1)[-1]
        elif path.startswith("/wiki/"):
            title = path[len("/wiki/"):].replace("_", " ")
        elif path == "/w/index.php":
            title = query.get("title", [None])[0]
        else:
            return None
        if not title and not revision:
            return None
        params = {"action": "parse", "format": "json", "formatversion": 2, "maxlag": 5,
                  "prop": "text|revid|displaytitle|properties|sections|externallinks", "redirects": 1}
        if revision:
            params["oldid"] = _positive(revision)
        else:
            params["page"] = title
        return {"provider": "wikipedia", "language": language, "source_url": url,
                "api_url": f"https://{language}.wikipedia.org/w/api.php?" + urlencode(params),
                **({"revision_id": params["oldid"]} if revision else {})}
    if host not in {"wikidata.org", "www.wikidata.org", "m.wikidata.org"}:
        return None
    entity_id = None
    if path.startswith(("/wiki/", "/entity/")):
        entity_id = path.split("/", 2)[-1].removeprefix("Special:EntityData/").removeprefix("Property:").removesuffix(".json")
    elif path == "/w/index.php":
        entity_id = query.get("title", [""])[0].removeprefix("Property:")
    if not entity_id or not _ENTITY.fullmatch(entity_id):
        return None
    language = source_language(query.get("uselang", [""])[0])
    revision = query.get("revision", query.get("oldid", [None]))[0]
    api_url = "https://www.wikidata.org/wiki/Special:EntityData/" + entity_id + ".json"
    if revision:
        api_url += "?" + urlencode({"revision": _positive(revision)})
    return {"provider": "wikidata", "language": language, "entity_id": entity_id,
            "source_url": url, "api_url": api_url,
            **({"revision_id": _positive(revision)} if revision else {})}


def _page(payload):
    page = _payload(payload).get("parse")
    if not isinstance(page, dict) or not isinstance(page.get("title"), str):
        raise ValueError("Expected a parsed Wikipedia article")
    _positive(page.get("pageid"))
    _positive(page.get("revid"))
    if not isinstance(page.get("text"), str):
        raise ValueError("Expected Wikipedia formatversion=2 article HTML")
    return page


def _entity_record(payload):
    entities = _payload(payload).get("entities")
    if not isinstance(entities, dict) or len(entities) != 1:
        raise ValueError("Expected one Wikidata entity")
    entity = next(iter(entities.values()))
    if not isinstance(entity, dict) or "missing" in entity:
        raise ValueError("Wikidata entity is missing")
    _entity(entity.get("id"))
    _positive(entity.get("lastrevid"))
    if not isinstance(entity.get("claims"), dict):
        raise ValueError("Wikidata response has no structured statements")
    return entity


def _label(entity, name, language):
    values = entity.get(name) or {}
    if not isinstance(values, dict):
        return None, None
    for code in dict.fromkeys((language, "mul")):
        term = values.get(code)
        if isinstance(term, dict) and isinstance(term.get("value"), str):
            return term["value"], code
    return None, None


def _metadata(payload, kind, language):
    if kind == "wikipedia":
        page = _page(payload)
        revision = _positive(page["revid"])
        url = f"https://{language}.wikipedia.org/wiki/" + quote(page["title"].replace(" ", "_"), safe="")
        properties = page.get("properties") or {}
        entity_id = properties.get("wikibase_item") if isinstance(properties, dict) else None
        return {"provider": kind, "content_kind": "encyclopedia_article", "language": language,
                "page_id": _positive(page["pageid"]), "revision_id": revision, "title": page["title"],
                "canonical_url": url, "revision_url": f"https://{language}.wikipedia.org/w/index.php?oldid={revision}",
                **({"entity_id": entity_id} if isinstance(entity_id, str) and _ENTITY.fullmatch(entity_id) else {})}
    entity = _entity_record(payload)
    entity_id, revision = entity["id"], _positive(entity["lastrevid"])
    label, label_language = _label(entity, "labels", language)
    return {"provider": kind, "content_kind": "structured_entity", "language": language,
            "entity_id": entity_id, "revision_id": revision, "modified": entity.get("modified"),
            "title": label or entity_id, **({"label_language": label_language} if label_language else {}),
            "canonical_url": "https://www.wikidata.org/wiki/" + entity_id,
            "revision_url": f"https://www.wikidata.org/w/index.php?title={entity_id}&oldid={revision}",
            "statement_count": sum(len(values) for values in entity["claims"].values() if isinstance(values, list))}


def fetch_source(url, path: Path, limits, previous=None, *, gateway=None):
    """Capture unchanged API JSON with provider metadata, or return None for other URLs."""
    request = source_request(url)
    if request is None:
        return None
    fetched = fetch_url(request["api_url"], path, limits, previous, gateway=gateway)
    if fetched["revalidated"]:
        return fetched
    try:
        payload = json.loads(path.read_bytes())
        metadata = _metadata(payload, request["provider"], request["language"])
        if request.get("revision_id") and request["revision_id"] != metadata["revision_id"]:
            raise ValueError("Wikimedia response differs from the requested revision")
        if request.get("entity_id") and request["entity_id"] != metadata.get("entity_id"):
            raise ValueError("Wikidata response differs from the requested entity")
    except (ValueError, TypeError, KeyError) as error:
        raise DownloadError("wikimedia_" + error.code if isinstance(error, APIError) else "invalid_wikimedia_response", str(error)) from error
    return {**fetched, "source_media_type": fetched["media_type"],
            "media_type": MIME_TYPES[request["provider"]] + "; language=" + request["language"],
            "filename": (metadata.get("entity_id") if request["provider"] == "wikidata" else str(metadata["page_id"]))
                        + "." + request["provider"] + ".json",
            "wikimedia": {**metadata, "source_url": url}}


def media_profile(media_type):
    header = Message()
    header["Content-Type"] = media_type
    kind = next((kind for kind, mime in MIME_TYPES.items() if header.get_content_type() == mime), None)
    return (kind, source_language(header.get_param("language") or "")) if kind else (None, None)


def _json(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def _snak(snak):
    kind = snak.get("snaktype")
    if kind == "somevalue":
        return "somevalue (unknown value)"
    if kind == "novalue":
        return "novalue (no value)"
    if kind != "value" or "datavalue" not in snak:
        raise ValueError("Malformed Wikidata statement value")
    # Keep quantity precision, units, calendar, language and unfamiliar datatypes.
    return _json(snak["datavalue"]) + (" [datatype=" + str(snak["datatype"]) + "]" if snak.get("datatype") else "")


def _statement_text(property_id, statement, *, legacy=False):
    snak = statement["mainsnak"]
    if snak.get("property") != property_id:
        raise ValueError("Wikidata statement property differs from its group")
    title = f"Statement {statement['id']} · {property_id}" if legacy else f"Property {property_id}"
    lines = [f"{title} · rank={statement.get('rank', 'unknown')}",
             "Value: " + _snak(snak)]
    qualifiers = statement.get("qualifiers") or {}
    for qualifier_id, values in qualifiers.items():
        for value in values:
            lines.append(f"Qualifier {qualifier_id}: " + _snak(value))
    references = statement.get("references") or []
    if not references:
        lines.append("References: none supplied by Wikidata")
    for index, reference in enumerate(references, 1):
        lines.append(f"Reference {index}" + (" · hash=" + str(reference["hash"]) if legacy and reference.get("hash") else ""))
        for reference_id, values in reference["snaks"].items():
            for value in values:
                lines.append(f"  {reference_id}: " + _snak(value))
    return "\n".join(lines)


def parse_file(path, parser, limits, view):
    """Use the common bounded parser view; locators address the retained revision."""
    kind, language = media_profile(parser["media_type"])
    payload = _payload(json.loads(path.read_bytes()))
    metadata = _metadata(payload, kind, language)
    if kind == "wikipedia":
        return _wikipedia(payload, metadata, parser, limits, view)
    entity = _entity_record(payload)
    legacy = parser["implementation"] == "wikimedia-1"
    prefix = f"wikidata:{entity['id']}@{metadata['revision_id']}"
    terms = {name: entity.get(name) or {} for name in ("labels", "descriptions", "aliases")}
    header = [metadata["title"], metadata["revision_url"]]
    if legacy:
        header.append("Wikidata structured statements; source references have not been independently checked.")
    header.append("Language-tagged labels, descriptions and aliases: " + _json(terms))
    expected = 1 + metadata["statement_count"]
    if view.add("\n".join(header), prefix + "/entity"):
        for property_id, statements in entity["claims"].items():
            for statement in statements:
                if not view.add(_statement_text(property_id, statement, legacy=legacy), prefix + "/statement:" + str(statement["id"])):
                    break
            else:
                continue
            break
    note = ("Wikidata statements retain ranks, datatypes, qualifiers and reference snaks; referenced entities and URLs are not fetched or verified"
            if legacy else "Wikidata statements with their ranks, datatypes, qualifiers and source references")
    result = view.result(parser, title=metadata["title"], expected=expected, note=note)
    result["document"] = {"title": metadata["title"], "identifiers": [
        {"scheme": "wikidata", "value": entity["id"], "origin": "wikidata_entity"},
        {"scheme": "url", "value": metadata["canonical_url"], "origin": "wikidata_entity"}],
        "links": [], "links_complete": False, "identity_basis": "source_declared", "content_extent": "structured_entity"}
    result["wikimedia"] = metadata
    return result


def _wikipedia(payload, metadata, parser, limits, view):
    from bs4 import BeautifulSoup, Comment, NavigableString, Tag
    page = _page(payload)
    soup = BeautifulSoup(page["text"], "html.parser")
    for node in soup.select("script, style, noscript, template, .mw-editsection, [hidden], [aria-hidden='true']"):
        node.decompose()
    body = soup.select_one(".mw-parser-output") or soup
    names = {"h1", "h2", "h3", "h4", "h5", "h6", "p", "ul", "ol", "table", "pre", "blockquote", "figure"}
    # Traverse wrappers in document order. Lists/tables retain their descendants
    # once, and text outside conventional paragraph tags remains readable.
    def article_blocks(node):
        if isinstance(node, Comment):
            return
        if isinstance(node, NavigableString):
            if node.strip():
                yield str(node).strip(), None
        elif isinstance(node, Tag):
            if node.name in names:
                yield node.get_text("\n", strip=True), node.get("id")
            else:
                for child in node.children:
                    yield from article_blocks(child)
    blocks = list(article_blocks(body))
    prefix = f"wikipedia:{metadata['language']}:{metadata['page_id']}@{metadata['revision_id']}"
    expected = 1 + len(blocks)
    if view.add(metadata["title"] + "\n" + metadata["revision_url"], prefix + "/article"):
        for index, (text, anchor) in enumerate(blocks, 1):
            locator = prefix + "/block:" + str(index)
            if anchor:
                locator += "#" + str(anchor)
            if not view.add(text, locator):
                break
    links = [{"href": urljoin(metadata["canonical_url"], node["href"]),
              "text": node.get_text(" ", strip=True), "rel": list(node.get("rel") or [])}
             for node in body.find_all("a", href=True, limit=limits.max_units + 1)]
    result = view.result(parser, title=metadata["title"], expected=expected,
                         note="Wikipedia article HTML from the retained revision; citation text is retained, linked sources and media are not fetched or verified")
    result["document"] = {"title": metadata["title"], "identifiers": [
        {"scheme": "wikipedia", "value": f"{metadata['language']}:{metadata['page_id']}", "origin": "wikipedia_article"},
        {"scheme": "url", "value": metadata["canonical_url"], "origin": "wikipedia_article"}],
        "links": links[:limits.max_units], "links_complete": len(links) <= limits.max_units,
        "identity_basis": "source_declared", "content_extent": "encyclopedia_article"}
    result["wikimedia"] = metadata
    return result
