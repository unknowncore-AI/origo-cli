"""Public research catalogs: native requests and explicit response mappings."""
from html.parser import HTMLParser
from urllib.parse import quote, urlencode
from urllib.request import Request

from . import wikimedia


CATALOGS = {
    "crossref": ("https://api.crossref.org/works", "Scholarly publications and DOI metadata"),
    "openalex": ("https://api.openalex.org/works", "Scholarly works, authors and open-access locations"),
    "europepmc": ("https://www.ebi.ac.uk/europepmc/webservices/rest/search", "Life-science articles, preprints and full-text locations"),
    "datacite": ("https://api.datacite.org/dois", "Datasets, software and other DOI research objects"),
    "openlibrary": ("https://openlibrary.org/search.json", "Books, editions and authors"),
    "github": ("https://api.github.com/search/repositories", "Software repositories and their original documentation"),
    "npm": ("https://registry.npmjs.org/-/v1/search", "JavaScript and TypeScript packages"),
    "dblp": ("https://dblp.org/search/publ/api", "Computer-science publications and original source links"),
    "wikipedia": ("https://en.wikipedia.org/w/api.php", "Wikipedia encyclopedia articles in the configured source language"),
    "wikidata": ("https://www.wikidata.org/w/api.php", "Wikidata entities; acquire statements, qualifiers and references before using them"),
}
OPTIONAL_KEYS = {"github": "GITHUB_TOKEN", "openalex": "OPENALEX_API_KEY"}


class _SnippetHTML(HTMLParser):
    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.parts, self.hidden = [], 0

    def handle_starttag(self, tag, attrs):
        name = tag.rsplit(":", 1)[-1]
        if name in {"script", "style"}:
            self.hidden += 1
        elif name in {"p", "div", "br", "li", "tr", "title", "section", "sec"}:
            self.parts.append(" ")

    def handle_endtag(self, tag):
        name = tag.rsplit(":", 1)[-1]
        if name in {"script", "style"}:
            self.hidden = max(0, self.hidden - 1)
        elif name in {"p", "div", "li", "tr", "title", "section", "sec"}:
            self.parts.append(" ")

    def handle_data(self, data):
        if not self.hidden:
            self.parts.append(data)


def plain_snippet(value):
    """Strip provider HTML/JATS markup without requiring document dependencies."""
    parser = _SnippetHTML()
    parser.feed(value if isinstance(value, str) else "")
    parser.close()
    return " ".join("".join(parser.parts).split())


def request(provider, query, limit, secret, headers):
    kind = provider.kind
    if kind in wikimedia.PROVIDERS:
        return wikimedia.search_request(provider, query, limit, headers)
    params = {
        "crossref": {"query": query, "rows": limit},
        "openalex": {"search": query, "per_page": limit},
        "europepmc": {"query": query, "pageSize": limit, "format": "json", "resultType": "core"},
        "datacite": {"query": query, "page[size]": limit},
        "openlibrary": {"q": query, "limit": limit, "fields": "key,title,author_name,first_publish_year,edition_key,subject"},
        "github": {"q": query, "per_page": limit},
        "npm": {"text": query, "size": limit},
        "dblp": {"q": query, "h": limit, "format": "json"},
    }[kind]
    if secret and kind in OPTIONAL_KEYS:
        headers["Authorization"] = "Bearer " + secret
    if kind == "github":
        headers["Accept"] = "application/vnd.github+json"
        headers["X-GitHub-Api-Version"] = "2022-11-28"
    return Request(provider.endpoint + "?" + urlencode(params), headers=headers)


def _list(value):
    return value if isinstance(value, list) else []


def _names(value):
    return ", ".join(str(name) for name in _list(value) if name)


def _doi(value):
    return "https://doi.org/" + quote(value, safe="/") if value else ""


def _date(record):
    for name in ("published", "published-online", "published-print", "issued"):
        parts = record.get(name, {}).get("date-parts", [])
        if parts and parts[0]:
            return "-".join(str(value).zfill(2) for value in parts[0])
    return ""


def rows(kind, payload, *, language="en"):
    if not isinstance(payload, dict):
        raise ValueError("Expected catalog object")
    if kind in wikimedia.PROVIDERS:
        return wikimedia.search_rows(kind, payload, language)
    try:
        records = {
            "crossref": lambda: payload["message"]["items"],
            "openalex": lambda: payload["results"],
            "europepmc": lambda: payload["resultList"]["result"],
            "datacite": lambda: payload["data"],
            "openlibrary": lambda: payload["docs"],
            "github": lambda: payload["items"],
            "npm": lambda: payload["objects"],
            "dblp": lambda: payload["result"]["hits"].get("hit", []),
        }[kind]()
    except (KeyError, TypeError):
        raise ValueError("Invalid catalog response") from None
    if not isinstance(records, list):
        raise ValueError("Expected catalog result list")
    result = []
    for item in records:
        try:
            result.append(_record(kind, item) if isinstance(item, dict) else None)
        except (KeyError, TypeError, ValueError, AttributeError):
            result.append(None)
    return result


def _record(kind, item):
    if kind == "crossref":
        return {"url": item.get("URL") or _doi(item.get("DOI")),
                "title": next(iter(_list(item.get("title"))), ""), "snippet": item.get("abstract", ""),
                "authors": _names([" ".join(filter(None, [author.get("given"), author.get("family")]))
                                   for author in _list(item.get("author")) if isinstance(author, dict)]),
                "published_at": _date(item), "object_type": item.get("type", "paper"),
                "pdf_url": next((link.get("URL", "") for link in _list(item.get("link"))
                                 if isinstance(link, dict) and link.get("content-type") == "application/pdf"), "")}
    if kind == "openalex":
        location = item.get("best_oa_location") or item.get("primary_location") or {}
        index = item.get("abstract_inverted_index") or {}
        words = sorted((position, word) for word, positions in index.items() for position in positions)
        return {"url": item.get("doi") or location.get("landing_page_url") or item.get("id"),
                "title": item.get("display_name"), "snippet": " ".join(word for _, word in words),
                "authors": _names([author.get("author", {}).get("display_name") for author in _list(item.get("authorships"))]),
                "published_at": item.get("publication_date"), "pdf_url": location.get("pdf_url"), "object_type": item.get("type", "paper")}
    if kind == "europepmc":
        links = _list((item.get("fullTextUrlList") or {}).get("fullTextUrl"))
        return {"url": _doi(item.get("doi")) or ("https://europepmc.org/article/" + quote(item.get("source", "MED"), safe="") + "/" + quote(str(item.get("id", "")), safe="")),
                "title": item.get("title"), "snippet": item.get("abstractText"), "authors": item.get("authorString"),
                "published_at": item.get("firstPublicationDate") or str(item.get("pubYear", "")), "object_type": "paper",
                "pdf_url": next((link.get("url", "") for link in links if link.get("documentStyle") == "pdf"), "")}
    if kind == "datacite":
        fields = item.get("attributes") or {}
        return {"url": _doi(fields.get("doi") or item.get("id")),
                "title": next((title.get("title") for title in _list(fields.get("titles")) if title.get("title")), ""),
                "snippet": "\n".join(part.get("description", "") for part in _list(fields.get("descriptions"))),
                "authors": _names([author.get("name") for author in _list(fields.get("creators"))]),
                "published_at": str(fields.get("publicationYear", "")),
                "object_type": (fields.get("types") or {}).get("resourceTypeGeneral", "research_object")}
    if kind == "openlibrary":
        key = str(item.get("key", ""))
        return {"url": "https://openlibrary.org/" + (key.lstrip("/") if "/" in key else "works/" + key) if key else "",
                "title": item.get("title"), "authors": _names(item.get("author_name")),
                "published_at": str(item.get("first_publish_year", "")), "object_type": "book",
                "snippet": _names(item.get("subject"))}
    if kind == "github":
        return {"url": item.get("html_url"), "title": item.get("full_name"), "snippet": item.get("description"),
                "authors": (item.get("owner") or {}).get("login"), "published_at": item.get("created_at"),
                "object_type": "repository"}
    if kind == "npm":
        package = item.get("package") or {}
        return {"url": (package.get("links") or {}).get("npm"), "title": package.get("name"),
                "snippet": package.get("description"), "published_at": package.get("date"),
                "authors": (package.get("publisher") or {}).get("username"), "object_type": "package"}
    info = item.get("info") or {}
    authors = (info.get("authors") or {}).get("author", [])
    authors = authors if isinstance(authors, list) else [authors]
    return {"url": info.get("ee") or info.get("url"), "title": info.get("title"),
            "authors": _names([name.get("text") if isinstance(name, dict) else name for name in authors]),
            "published_at": info.get("year"), "snippet": info.get("venue"), "object_type": "paper"}
