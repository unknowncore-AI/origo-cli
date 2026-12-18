"""Identity observations from acquired source bytes, never from search or overview prose."""
from __future__ import annotations

import re
from urllib.parse import unquote, urljoin, urlsplit, urlunsplit

from .download import normalize_url


def url_identity(value):
    parts = urlsplit(normalize_url(value))
    host = parts.hostname.lower()
    if ":" in host:
        host = "[" + host + "]"
    port = parts.port
    if port and (parts.scheme, port) not in {("http", 80), ("https", 443)}:
        host += ":" + str(port)
    return urlunsplit((parts.scheme.lower(), host, parts.path or "/", parts.query, ""))


def identifier(value):
    if not isinstance(value, dict) or set(value) != {"scheme", "value"}:
        raise ValueError("Identifier requires scheme and value")
    scheme, text = value["scheme"].strip().lower(), value["value"].strip()
    if not scheme or not text:
        raise ValueError("Identifier scheme and value must be nonempty")
    if scheme == "url":
        text = url_identity(text)
    elif scheme == "doi":
        for prefix in ("https://doi.org/", "http://doi.org/", "https://dx.doi.org/", "http://dx.doi.org/", "doi:"):
            if text.lower().startswith(prefix):
                text = text[len(prefix):]
                break
        text = unquote(text).strip().casefold()
    elif scheme == "arxiv":
        text = text.removeprefix("arXiv:").removeprefix("arxiv:").strip().removesuffix(".pdf").casefold()
    elif scheme == "isbn":
        text = text.replace("-", "").replace(" ", "").upper()
    return {"scheme": scheme, "value": text}


def url_identifiers(url):
    value = url_identity(url)
    parts = urlsplit(value)
    result = [{"scheme": "url", "value": value}]
    if parts.hostname in {"doi.org", "dx.doi.org"} and parts.path.startswith("/10."):
        result.append(identifier({"scheme": "doi", "value": parts.path[1:]}))
    if parts.hostname in {"arxiv.org", "www.arxiv.org", "export.arxiv.org"}:
        for prefix in ("/abs/", "/pdf/", "/html/"):
            if parts.path.startswith(prefix):
                result.append(identifier({"scheme": "arxiv", "value": parts.path[len(prefix):]}))
                break
    return result


def matches(expected, observed):
    expected, observed = identifier(expected), identifier(observed)
    if expected["scheme"] != observed["scheme"]:
        return False
    if expected["scheme"] == "arxiv" and not re.search(r"v\d+$", expected["value"]):
        return expected["value"] == re.sub(r"v\d+$", "", observed["value"])
    return expected == observed


def html_document(soup, body, limits, *, include_base=False, include_pdf_links=False):
    """Structured self-identification and literal source links; no topical inference."""
    ids, links, pdf_links = [], [], []
    title = None
    schemes = {"citation_doi": "doi", "citation_arxiv_id": "arxiv", "citation_isbn": "isbn"}
    for node in soup.find_all("meta"):
        name = str(node.get("name") or node.get("property") or "").lower()
        value = str(node.get("content") or "").strip()
        if not value:
            continue
        if name == "citation_title":
            title = value
        if include_pdf_links and name == "citation_pdf_url":
            pdf_links.append({"href": value, "rel": [], "text": "", "media_type": "application/pdf",
                              "origin": "html_meta:citation_pdf_url"})
        scheme = schemes.get(name)
        if name in {"dc.identifier", "dcterms.identifier"}:
            scheme = "doi" if value.lower().startswith(("doi:", "10.", "https://doi.org/")) else "url" if value.startswith(("http://", "https://")) else None
        if name == "og:url":
            scheme = "url"
        if scheme:
            try:
                ids.append({**identifier({"scheme": scheme, "value": value}), "origin": "html_meta:" + name})
            except ValueError:
                pass
    canonical = soup.find("link", rel="canonical")
    if canonical and canonical.get("href"):
        links.append({"href": canonical["href"], "rel": ["canonical"], "text": ""})
    for node in body.find_all("a", href=True):
        if len(links) >= limits.max_units:
            break
        links.append({"href": node["href"], "rel": list(node.get("rel") or []),
                      "text": node.get_text(" ", strip=True)})
    if include_pdf_links:
        for node in soup.find_all("link", href=True):
            relations = list(node.get("rel") or [])
            media_type = str(node.get("type") or "").split(";", 1)[0].strip().lower()
            if "alternate" in {value.lower() for value in relations} and media_type == "application/pdf":
                pdf_links.append({"href": node["href"], "rel": relations, "text": str(node.get("title") or ""),
                                  "media_type": media_type, "origin": "html_link:alternate"})
        # Keep existing canonical/body link indices; declarations follow them.
        links.extend(pdf_links[:max(0, limits.max_units - len(links))])
    heading = body.find("h1")
    title = title or (heading.get_text(" ", strip=True) if heading else None) or (soup.title.get_text(" ", strip=True) if soup.title else None)
    document = {"title": title, "identifiers": ids, "links": links,
                "links_complete": len(body.find_all("a", href=True)) + bool(canonical) + len(pdf_links) <= limits.max_units,
                "identity_basis": "source_declared", "content_extent": "static_web_page"}
    if include_base:
        base = soup.find("base", href=True)
        if base is not None:
            document["base_href"] = base["href"]
    return document


def front_identifiers(text):
    """Read explicit leading identifier labels, not IDs in a bibliography or prose."""
    result = []
    for line in text.splitlines():
        if re.match(r"^\s*(abstract|references|bibliography)\s*:?\s*$", line, re.I):
            break
        match = re.fullmatch(r"\s*(doi|arxiv)\s*:\s*(\S+)\s*", line, re.I)
        if match:
            result.append({**identifier({"scheme": match[1], "value": match[2]}), "origin": "front_matter_label"})
    return result


def document_links(document, source_url):
    """Resolve retained literal links against their source's declared base."""
    base = source_url or ""
    if isinstance(document.get("base_href"), str):
        try:
            candidate = urljoin(base, document["base_href"].strip())
            parsed = urlsplit(candidate)
            _ = parsed.port
            if parsed.scheme not in {"data", "javascript"}:
                base = candidate
        except ValueError:
            pass
    links = []
    for index, link in enumerate(document.get("links", [])):
        try:
            url = url_identity(urljoin(base, link["href"]))
        except ValueError:
            continue
        links.append({**link, "index": index, "url": url})
    return links


def observed(material, representation=None):
    retrieval = material.get("metadata", {}).get("retrieval", {})
    final = retrieval.get("final_url")
    urls, ids = [], []
    if final:
        urls.append(url_identity(final))
        ids.extend({**value, "origin": "retrieval_final_url"} for value in url_identifiers(final))
    document = (representation or {}).get("metadata", {}).get("parsing", {}).get("document", {})
    for value in document.get("identifiers", []):
        ids.append({**identifier({key: value[key] for key in ("scheme", "value")}), "origin": value["origin"]})
    return {"identifiers": ids, "source_urls": urls, "title": document.get("title"),
            "identity_basis": "source_declared", "links": document_links(document, final),
            "links_complete": document.get("links_complete"), "content_extent": document.get("content_extent")}
