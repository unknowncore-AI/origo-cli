"""Readable Markdown over an overview record; no source or binding is changed."""
import json
import re

from ._storage import encoded


def _reads(source):
    reads = [source.get("read"), source.get("read_handle"),
             (source.get("structure") or {}).get("read"),
             (source.get("source_overview") or {}).get("read")]
    for location in source.get("locations", []):
        reads.extend([location.get("read"), location.get("read_handle")])
    reads = [read for read in reads if read]
    if not reads:
        for name in ("material_ref", "representation_ref"):
            if source.get(name):
                scope = (source.get("representation_scope", source.get("scope"))
                         if name == "representation_ref" else source.get("scope"))
                reads.append({"action": "read", "ref": source[name], **({"scope": scope} if scope else {})})
    return list({encoded(read): read for read in reads}.values())


def _read_ref(read):
    return read.get("ref", read)


def _locator(value):
    names = {"page", "paragraph", "sheet", "row", "column", "cell", "slide", "block", "line", "section", "chapter", "spine"}
    result = []
    for part in re.split(r"/(?=[a-z_]+:)", value):
        name, separator, position = part.partition(":")
        result.append(f"{name} {position}" if separator and name in names else
                      position if name == "href" and separator else part)
    return result


def _position(value):
    return ", ".join(f"{label} {value[name]}" for name, label in (("unit", "source unit index"), ("character", "character"))
                     if name in value)


def _range(value):
    if not value or not value.get("start"):
        return ""
    start = _position(value["start"])
    return start + " to " + _position(value["end"]) if value.get("end") else start + " onward"


def _locations(source):
    result = []
    for location in source.get("locations", []):
        parts = [f"{name} {location[name]}" for name in
                 ("page", "paragraph", "sheet", "row", "column", "cell", "slide", "block", "line", "section", "chapter")
                 if name in location]
        if location.get("locator"):
            parts.extend(_locator(location["locator"]))
        parts = list(dict.fromkeys(parts))
        if "source_start" in location and "source_end" in location:
            parts.append(f"characters {location['source_start']}:{location['source_end']}")
        if parts:
            result.append(", ".join(parts))
    if result:
        return "; ".join(dict.fromkeys(result))
    if source.get("source_range"):
        return _range(source["source_range"])
    if "start" in source and "end" in source and source["start"] != source["end"]:
        return f"parsed characters {source['start']}:{source['end']}"
    return ""


def _notes(value):
    if isinstance(value, str):
        return [value] if value else []
    if not isinstance(value, dict):
        return []
    result = [value[name] for name in ("message", "note") if value.get(name)]
    if value.get("reason"):
        result.insert(0, value["reason"].replace("_", " "))
    if value.get("code") and not value.get("message"):
        result.insert(0, value["code"].replace("_", " "))
    if value.get("empty_units"):
        result.append(f"Source units with no extracted text: {value['empty_units']}.")
    for name in ("error", "parsing", "coverage", "ocr"):
        result.extend(_notes(value.get(name)))
    for issue in value.get("issues", []):
        location = _locations({"locations": [issue]})
        result.extend((location + ": " if location else "") + note for note in _notes(issue))
    return list(dict.fromkeys(result))


def render(record, ref, *, bindings=None):
    """Keep authored prose intact; use only retained references and existing links."""
    sections = []
    for section in record.get("sections", []):
        if (not section.get("inputs") and not _reads(section) and record["source"].get("representation_ref")
                and section.get("byte_end", 0) > section.get("byte_start", 0)):
            section = {**section, "read": {"action": "read", "ref": record["source"]["representation_ref"],
                       "scope": record["source"].get("representation_scope", record["source"]["scope"]),
                       "offset": section["byte_start"],
                       "limit": section["byte_end"] - section["byte_start"]}}
        sections.append(section)
    sources = [record["source"], *(source for section in sections for source in [section, *section.get("inputs", [])])]
    coverage = record.get("coverage", {})
    gaps = [("Not interpreted", source) for source in coverage.get("unrepresented_ranges", [])]
    gaps.extend(("Source gap", source) for source in coverage.get("source_gaps", []))
    if coverage.get("unparsed_source"):
        gaps.append(("Not parsed", coverage["unparsed_source"]))
    for source in [*sources, *record.get("collection", {}).get("members", [])]:
        if source.get("unread") or source.get("error"):
            gaps.append(("Not read" if source.get("unread") else "Source issue", source))
    reads = {encoded(read): read for source in [*sources, *(source for _, source in gaps)] for read in _reads(source)}
    numbers = {key: number for number, key in enumerate(reads, 1)}
    refs = {encoded(_read_ref(read)): _read_ref(read) for read in reads.values()}
    files = bindings.lookup_many(refs.values()) if bindings is not None else {}

    def citation(read):
        label = f"Source {numbers[encoded(read)]}"
        file = files.get(encoded(_read_ref(read)))
        return f"[{label}]({file['uri']})" if file else label

    def source_line(source, heading=None):
        parts = [source["path"]] if source.get("path") and source["path"] != heading else []
        location = _locations(source)
        if location:
            parts.append(location)
        parts.extend(citation(read) for read in _reads(source))
        return "; ".join(parts)

    def prose(source):
        if source.get("overview"):
            lines.extend([source["overview"], ""])
        if source.get("request_view"):
            lines.extend(["Request-specific view:", "", source["request_view"], ""])

    identity = record.get("material_identity") or {}
    title = identity.get("title", record["source"]["title"])
    lines = ["# " + " ".join(title.split()), ""]
    if identity.get("material_type"):
        lines.extend(["Type: " + identity["material_type"], ""])
    if identity.get("tags"):
        lines.extend(["Tags: " + ", ".join(identity["tags"]), ""])
    lines.extend(["## Material Overview", "", record["overview"], ""])
    if record.get("request_view"):
        lines.extend(["## Request-Specific View", "", record["request_view"], ""])
    if _reads(record["source"]):
        lines.extend(["Sources: " + "; ".join(citation(read) for read in _reads(record["source"])), ""])
    lines.extend(["## Source Sections", ""])
    for number, section in enumerate(sections, 1):
        inputs = section.get("inputs", [])
        paths = list(dict.fromkeys(source.get("path") for source in inputs))
        heading = section.get("path") or (paths[0] if len(paths) == 1 else None) or f"Section {number}"
        lines.extend(["### " + " ".join(heading.split()), ""])
        for source in inputs or [section]:
            line = source_line(source, heading)
            if line:
                lines.extend([line, ""])
            if inputs:
                prose(source)
        prose(section)
    lines.extend(["## Coverage", ""])
    if record.get("detail"):
        lines.append("- Detail: " + record["detail"])
    if coverage.get("status"):
        lines.append("- Representation: " + coverage["status"])
    if "represented_chars" in coverage and "total_chars" in coverage:
        lines.append(f"- Parsed characters covered: {coverage['represented_chars']} / {coverage['total_chars']}")
    if "represented_sections" in coverage and "total_sections" in coverage:
        lines.append(f"- Source sections covered: {coverage['represented_sections']} / {coverage['total_sections']}")
    parsing = coverage.get("source_parsing") or {}
    if parsing:
        lines.append("- Source parsing: " + parsing.get("status", "not_reported").replace("_", " "))
    for name, label in (("total_files", "Source files"), ("parsed_files", "Parsed files"),
                        ("unread_files", "Unread files"), ("partial_files", "Partially parsed files")):
        if name in parsing:
            lines.append(f"- {label}: {parsing[name]}")
    if parsing.get("inventory_complete") is False:
        lines.append("- Source inventory is incomplete.")
    if parsing.get("coverage", {}).get("source_exhausted") is False:
        lines.append("- Original source has unread content.")
    lines.append("")
    for note in dict.fromkeys([*_notes(coverage), *_notes(parsing)]):
        lines.extend([note, ""])
    shown_gaps = set()
    for label, source in gaps:
        line = ": ".join(part for part in (label, source_line(source)) if part)
        notes = _notes(source)
        key = (line, *notes)
        if key not in shown_gaps:
            shown_gaps.add(key)
            lines.extend([line + ".", ""])
            for note in notes:
                lines.extend([note, ""])
    lines.extend(["## Source Record", "", "Full context, exact source versions and intermediate stages remain in the overview record.", ""])
    for key, read in reads.items():
        lines.extend([f"### Source {numbers[key]}", "", "```json", json.dumps(read, ensure_ascii=False, indent=2), "```", ""])
    lines.extend(["### Overview Record", "", "```json", json.dumps(ref, ensure_ascii=False, indent=2), "```", ""])
    return "\n".join(lines)
