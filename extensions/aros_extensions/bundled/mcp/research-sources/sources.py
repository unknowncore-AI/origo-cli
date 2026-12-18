"""Read public scholarly metadata; configuration and retained materials have other owners."""
from __future__ import annotations

from html.parser import HTMLParser
from http.client import HTTPException
import json
from pathlib import Path
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.parse import quote, unquote, urlencode, urlsplit
from urllib.request import Request, urlopen
import xml.etree.ElementTree as ET

ATOM = {"a": "http://www.w3.org/2005/Atom", "o": "http://a9.com/-/spec/opensearch/1.1/",
        "x": "http://arxiv.org/schemas/atom"}
MAX_RESPONSE_BYTES = 4 * 1024 * 1024


class SourceError(Exception):
    def __init__(self, code, message, **details):
        super().__init__(message)
        self.error = {"code": code, "message": message, **details}


class PlainText(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.parts = []

    def handle_data(self, data):
        self.parts.append(data)

    def handle_starttag(self, tag, attrs):
        if tag in {"p", "br", "jats:p", "title", "jats:title"}:
            self.parts.append(" ")


def text(value):
    parser = PlainText()
    parser.feed(str(value or ""))
    return " ".join("".join(parser.parts).split())


def first(value):
    return value[0] if isinstance(value, list) and value else ""


def crossref_record(item, include_abstract):
    doi = item.get("DOI", "")
    record = {"source": "crossref", "id": doi, "title": text(first(item.get("title"))),
              "authors": [], "url": item.get("URL") or "https://doi.org/" + quote(doi, safe="/")}
    if doi:
        record["doi"] = doi
    for author in item.get("author", []):
        name = author.get("name") or " ".join(filter(None, (author.get("given"), author.get("family"))))
        if name:
            record["authors"].append({"name": name, **({"orcid": author["ORCID"]} if author.get("ORCID") else {})})
    for field in ("published", "published-print", "published-online", "issued"):
        parts = first((item.get(field) or {}).get("date-parts"))
        if parts:
            record["published"] = "-".join(str(value).zfill(4 if index == 0 else 2) for index, value in enumerate(parts))
            break
    optional = {"container_title": text(first(item.get("container-title"))), "volume": item.get("volume"),
                "issue": item.get("issue"), "pages": item.get("page")}
    if include_abstract and item.get("abstract"):
        optional["abstract"] = text(item["abstract"])
    record.update({key: value for key, value in optional.items() if value})
    return record


def arxiv_record(entry, include_abstract):
    def value(path):
        return " ".join((entry.findtext(path, "", ATOM) or "").split())
    original = value("a:id")
    if "/api/errors" in original:
        raise SourceError("upstream_error", value("a:summary") or value("a:title"), source="arxiv")
    identifier = original.split("/abs/", 1)[-1]
    record = {"source": "arxiv", "id": identifier, "arxiv_id": identifier,
              "title": value("a:title"), "url": original,
              "authors": [{"name": " ".join((author.findtext("a:name", "", ATOM)).split())}
                          for author in entry.findall("a:author", ATOM)]}
    for link in entry.findall("a:link", ATOM):
        if link.get("rel") == "alternate" and link.get("href"):
            record["url"] = link.get("href")
        if link.get("title") == "pdf" and link.get("href"):
            record["pdf_url"] = link.get("href")
    optional = {"published": value("a:published"), "doi": value("x:doi")}
    if include_abstract:
        optional["abstract"] = value("a:summary")
    record.update({key: value for key, value in optional.items() if value})
    return record


def nonempty(value, name):
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{name} must be a non-empty string")
    return value.strip()


def options(limit, include_abstract):
    if type(limit) is not int or not 1 <= limit <= 20:
        raise ValueError("limit must be an integer from 1 to 20")
    if not isinstance(include_abstract, bool):
        raise ValueError("include_abstract must be a boolean")


class Sources:
    def __init__(self, workspace=None, *, connection_file=None):
        self.connection_path = (Path(connection_file) if connection_file is not None else
                                Path(workspace) / "System/connections/research-sources.json")
        self.arxiv_lock = threading.Lock()
        self.arxiv_next = 0.0

    def configuration(self, source):
        try:
            config = json.loads(self.connection_path.read_text(encoding="utf-8-sig"))
            endpoint = config[source]["base_url"]
            if urlsplit(endpoint).scheme not in {"http", "https"} or not urlsplit(endpoint).netloc:
                raise ValueError("base_url must be an HTTP(S) URL")
            user_agent = nonempty(config["user_agent"], "user_agent")
            return config[source], endpoint, user_agent
        except (OSError, ValueError, KeyError, TypeError) as error:
            raise SourceError("configuration", f"Read or correct {self.connection_path}: {error}", source=source) from error

    def request(self, source, endpoint, parameters, *, suffix="", cancelled=None):
        settings, base, user_agent = self.configuration(source)
        if source == "crossref" and settings.get("mailto"):
            parameters = {**parameters, "mailto": settings["mailto"]}
        url = base.rstrip("/") + endpoint + suffix
        if parameters:
            url += ("&" if "?" in url else "?") + urlencode(parameters)

        def fetch():
            if cancelled and cancelled.is_set():
                raise SourceError("cancelled", "Request cancelled before contacting the source", source=source)
            if source == "arxiv":
                # A cancelled waiter has not consumed a network request slot.
                self.arxiv_next = time.monotonic() + 3.0
            try:
                with urlopen(Request(url, headers={"User-Agent": user_agent,
                             "Accept": "application/json" if source == "crossref" else "application/atom+xml"}), timeout=25) as response:
                    body = response.read(MAX_RESPONSE_BYTES + 1)
                if len(body) > MAX_RESPONSE_BYTES:
                    raise SourceError("response_too_large", "Metadata exceeded 4 MiB; narrow the query or request fewer records", source=source)
                return body
            except HTTPError as error:
                details = {"source": source, "http_status": error.code}
                if error.headers.get("Retry-After"):
                    details["retry_after"] = error.headers["Retry-After"]
                error.close()
                raise SourceError("http_error", f"{source} returned HTTP {error.code} {error.reason}; no automatic retry was made", **details) from error
            except (URLError, OSError, HTTPException) as error:
                raise SourceError("network_error", f"{source} request failed: {error}; no automatic retry was made", source=source) from error

        if source != "arxiv":
            return fetch()
        # The persistent MCP server shares this gate across its concurrent callers.
        # Keep the lock in the worker thread even if its JSON-RPC caller cancels.
        with self.arxiv_lock:
            delay = self.arxiv_next - time.monotonic()
            if delay > 0:
                if cancelled:
                    cancelled.wait(delay)
                else:
                    time.sleep(delay)
            return fetch()

    def crossref_search(self, query, limit=5, cursor="*", include_abstract=False, *, cancelled=None):
        query = nonempty(query, "query")
        cursor = nonempty(cursor, "cursor")
        options(limit, include_abstract)
        fields = "DOI,title,author,published,published-print,published-online,issued,URL,container-title,volume,issue,page"
        if include_abstract:
            fields += ",abstract"
        response = json.loads(self.request("crossref", "/works", {"query.bibliographic": query,
            "rows": limit, "cursor": cursor, "select": fields}, cancelled=cancelled))["message"]
        items = [crossref_record(item, include_abstract) for item in response["items"]]
        continuation = None
        if len(items) == limit and response.get("next-cursor"):
            continuation = {"query": query, "limit": limit, "cursor": response["next-cursor"], "include_abstract": include_abstract}
        return {"source": "crossref", "query": query, "items": items,
                "total_results": response.get("total-results"), "next": continuation}

    def crossref_doi(self, doi, include_abstract=False, *, cancelled=None):
        doi = nonempty(doi, "doi")
        if doi.lower().startswith(("https://doi.org/", "http://doi.org/", "https://dx.doi.org/", "http://dx.doi.org/")):
            doi = unquote(urlsplit(doi).path.lstrip("/"))
        elif doi.lower().startswith("doi:"):
            doi = doi[4:].strip()
        if not doi.startswith("10.") or "/" not in doi or any(character.isspace() for character in doi):
            raise ValueError("doi must be a DOI such as 10.1038/nphys1170 or its doi.org URL")
        options(1, include_abstract)
        response = json.loads(self.request("crossref", "/works/", {}, suffix=quote(doi, safe="/"), cancelled=cancelled))["message"]
        return {"source": "crossref", "query": doi, "items": [crossref_record(response, include_abstract)],
                "total_results": 1, "next": None}

    def arxiv_search(self, query, limit=5, start=0, sort_by="relevance", include_abstract=False, *, cancelled=None):
        query = nonempty(query, "query")
        options(limit, include_abstract)
        if type(start) is not int or start < 0:
            raise ValueError("start must be a non-negative integer")
        if sort_by not in {"relevance", "lastUpdatedDate", "submittedDate"}:
            raise ValueError("sort_by must be relevance, lastUpdatedDate or submittedDate")
        body = self.request("arxiv", "", {"search_query": query, "start": start,
            "max_results": limit, "sortBy": sort_by, "sortOrder": "descending"}, cancelled=cancelled)
        try:
            root = ET.fromstring(body)
        except ET.ParseError as error:
            raise SourceError("invalid_response", "arXiv returned invalid Atom XML: " + str(error), source="arxiv") from error
        items = [arxiv_record(entry, include_abstract) for entry in root.findall("a:entry", ATOM)]
        total = int(root.findtext("o:totalResults", namespaces=ATOM))
        continuation = None
        if items and start + len(items) < total:
            continuation = {"query": query, "limit": limit, "start": start + len(items),
                            "sort_by": sort_by, "include_abstract": include_abstract}
        return {"source": "arxiv", "query": query, "items": items, "total_results": total, "next": continuation}
