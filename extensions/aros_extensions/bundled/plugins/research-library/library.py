"""Deterministic source presentation. No network requests or workspace writes."""
from __future__ import annotations

import html
import json
from pathlib import Path
import re
from urllib.parse import quote, urlsplit


def author_names(record):
    return [author if isinstance(author, str) else author["name"] for author in record.get("authors", [])]


def source_url(record):
    value = record.get("url")
    if not value and record.get("doi"):
        value = "https://doi.org/" + quote(record["doi"], safe="/")
    if not value and record.get("arxiv_id"):
        value = "https://arxiv.org/abs/" + quote(record["arxiv_id"], safe="/")
    return value if value and urlsplit(value).scheme in {"http", "https"} else None


def cell(value):
    value = html.escape(str(value), quote=False).replace("|", "&#124;").replace("\n", " ").replace("\r", " ")
    return re.sub(r"([\\\[\]*`])", r"\\\1", value)


def markdown(records, title):
    lines = ["# " + cell(title), "", "| # | Title | Authors | Published | Source |", "| --- | --- | --- | --- | --- |"]
    for number, record in enumerate(records, 1):
        label = cell(record["title"])
        if url := source_url(record):
            label = f"[{label}](<{quote(url, safe='/:?&=%#@+;,~-._')}>)"
        identity = [str(record[key]) for key in ("source", "id", "doi", "arxiv_id") if record.get(key)]
        lines.append(f"| {number} | {label} | {cell('; '.join(author_names(record)))} | {cell(record.get('published', ''))} | {cell('; '.join(dict.fromkeys(identity)))} |")
    return "\n".join(lines) + "\n"


def tex(value):
    escapes = {"\\": r"\textbackslash{}", "{": r"\{", "}": r"\}", "&": r"\&", "%": r"\%",
               "$": r"\$", "#": r"\#", "_": r"\_", "~": r"\textasciitilde{}", "^": r"\textasciicircum{}"}
    return "".join(escapes.get(char, char) for char in " ".join(str(value).split()))


def bibtex(records):
    entries = []
    for number, record in enumerate(records, 1):
        fields = {"title": tex(record["title"])}
        authors = []
        for author in record.get("authors", []):
            if isinstance(author, dict) and author.get("family"):
                authors.append(tex(author["family"]) + (", " + tex(author["given"]) if author.get("given") else ""))
            else:
                name = author if isinstance(author, str) else author["name"]
                authors.append("{" + tex(name) + "}")
        if authors:
            fields["author"] = " and ".join(authors)
        date = record.get("published", "")
        if re.match(r"^\d{4}(?:$|[-/])", date):
            fields["year"] = date[:4]
        for field in ("doi", "volume", "number", "pages"):
            if record.get(field):
                fields[field] = tex(record[field])
        if record.get("issue") and not record.get("number"):
            fields["number"] = tex(record["issue"])
        if record.get("container_title"):
            fields["journal"] = tex(record["container_title"])
        if url := source_url(record):
            fields["url"] = tex(url)
        if record.get("arxiv_id"):
            fields.update(eprint=tex(record["arxiv_id"]), archivePrefix="arXiv")
        notes = [f"{key}: {record[key]}" for key in ("source", "id", "published") if record.get(key)]
        if notes:
            fields["note"] = tex("; ".join(notes))
        kind = "article" if record.get("container_title") else "misc"
        entries.append(f"@{kind}{{ref{number},\n" + ",\n".join(f"  {key} = {{{value}}}" for key, value in fields.items()) + "\n}")
    return "\n\n".join(entries) + ("\n" if entries else "")


def render(records, format, title="Research library"):
    if not isinstance(records, list) or not isinstance(title, str):
        raise ValueError("records must be a list and title must be text")
    for index, record in enumerate(records):
        if not isinstance(record, dict) or not isinstance(record.get("title"), str) or not record["title"].strip():
            raise ValueError(f"records[{index}] needs a nonempty title")
        for author in record.get("authors", []):
            if not (isinstance(author, str) or isinstance(author, dict) and isinstance(author.get("name"), str)):
                raise ValueError(f"records[{index}].authors must contain name strings or objects with name")
    if format == "markdown":
        content, media_type, filename = markdown(records, title), "text/markdown", "sources.md"
    elif format == "bibtex":
        content, media_type, filename = bibtex(records), "application/x-bibtex", "sources.bib"
    elif format == "html":
        data = json.dumps({"title": title, "records": records}, ensure_ascii=False, allow_nan=False).replace("<", "\\u003c")
        template = (Path(__file__).parent / "templates/library.html").read_text(encoding="utf-8")
        content, media_type, filename = template.replace("__LIBRARY_DATA__", data), "text/html", "sources.html"
    else:
        raise ValueError("format must be markdown, bibtex or html")
    return {"format": format, "media_type": media_type, "filename": filename,
            "record_count": len(records), "content": content}
