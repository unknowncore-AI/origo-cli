"""Bibliographic exchange formats; CSL data is the common editable record.

Source fields accompany each parsed record so an import never discards an
unmapped field. Original exchange files are retained by the bibliography owner.
"""
from __future__ import annotations

from copy import deepcopy
import json
import re
import xml.etree.ElementTree as ET


FORMATS = {"csl-json", "bibtex", "ris", "endnote-xml"}
MEDIA_TYPES = {"csl-json": "application/vnd.citationstyles.csl+json",
               "bibtex": "application/x-bibtex", "ris": "application/x-research-info-systems",
               "endnote-xml": "application/xml"}
EXTENSIONS = {"csl-json": "json", "bibtex": "bib", "ris": "ris", "endnote-xml": "xml"}

_BIB_TYPES = {"article": "article-journal", "book": "book", "booklet": "pamphlet",
    "inbook": "chapter", "incollection": "chapter", "inproceedings": "paper-conference",
    "conference": "paper-conference", "proceedings": "book", "phdthesis": "thesis",
    "mastersthesis": "thesis", "techreport": "report", "manual": "report", "unpublished": "manuscript",
    "online": "webpage", "dataset": "dataset", "software": "software", "misc": "document"}
_RIS_TYPES = {"JOUR": "article-journal", "JFULL": "periodical", "BOOK": "book", "CHAP": "chapter",
    "CONF": "paper-conference", "CPAPER": "paper-conference", "THES": "thesis", "RPRT": "report",
    "ELEC": "webpage", "DATA": "dataset", "COMP": "software", "PAT": "patent", "MGZN": "article-magazine",
    "NEWS": "article-newspaper", "UNPB": "manuscript", "MAP": "map", "GEN": "document"}
_ENDNOTE_TYPES = {"0": "article-journal", "1": "book", "2": "thesis", "3": "paper-conference",
    "5": "article-newspaper", "6": "software", "7": "chapter", "9": "article-magazine",
    "10": "report", "12": "webpage", "13": "patent", "18": "figure", "20": "dataset",
    "31": "document", "36": "manuscript"}

_BIB_FIELDS = {"title": "title", "journal": "container-title", "booktitle": "container-title",
    "publisher": "publisher", "address": "publisher-place", "volume": "volume", "number": "issue",
    "pages": "page", "edition": "edition", "doi": "DOI", "isbn": "ISBN", "issn": "ISSN", "url": "URL",
    "abstract": "abstract", "keywords": "keyword", "language": "language", "note": "note",
    "series": "collection-title", "chapter": "chapter-number", "urldate": "accessed", "eprint": "arXiv"}
_RIS_FIELDS = {"TI": "title", "T1": "title", "CT": "title", "T2": "container-title", "JF": "container-title",
    "JO": "container-title", "JA": "container-title-short", "PB": "publisher", "CY": "publisher-place",
    "VL": "volume", "IS": "issue", "ET": "edition", "DO": "DOI", "UR": "URL", "AB": "abstract",
    "N2": "abstract", "LA": "language", "N1": "note", "DB": "archive", "AN": "archive_location"}
_ENDNOTE_FIELDS = {"titles/title": "title", "titles/secondary-title": "container-title",
    "titles/short-title": "title-short", "periodical/abbr-1": "container-title-short",
    "publisher": "publisher", "pub-location": "publisher-place", "volume": "volume", "number": "issue",
    "pages": "page", "edition": "edition", "electronic-resource-num": "DOI", "isbn": "ISBN",
    "abstract": "abstract", "language": "language", "notes": "note", "accession-num": "archive_location"}


def _date(value):
    if isinstance(value, dict):
        return deepcopy(value)
    text = str(value or "").strip()
    found = re.fullmatch(r"(\d{4})(?:[-/](\d{1,2}))?(?:[-/](\d{1,2}))?/?", text)
    return {"date-parts": [[int(part) for part in found.groups() if part is not None]]} if found else {"literal": text}


def date_text(value):
    if not isinstance(value, dict):
        return str(value or "")
    parts = value.get("date-parts") or []
    if parts and isinstance(parts[0], list):
        return "-".join(str(part) if index == 0 else str(part).zfill(2) for index, part in enumerate(parts[0]))
    return str(value.get("literal", value.get("raw", "")))


def name_text(name):
    if name.get("literal"):
        return name["literal"]
    family = " ".join(filter(None, [name.get("non-dropping-particle"), name.get("family")]))
    result = ", ".join(filter(None, [family, name.get("given")]))
    return result + (", " + name["suffix"] if name.get("suffix") else "")


def _name(text):
    text = text.strip()
    if "," in text:
        family, given = text.split(",", 1)
        return {"family": family.strip(), "given": given.strip()}
    return {"literal": text}


def normalize_csl(value):
    if not isinstance(value, dict):
        raise ValueError("Each bibliographic record must be a CSL object")
    value = deepcopy(value)
    title = value.get("title")
    if not isinstance(title, str) or not title.strip():
        raise ValueError("A bibliographic record needs a title")
    value["title"] = title.strip()
    value.setdefault("type", "document")
    for field in ("type", "abstract", "note"):
        if field in value and not isinstance(value[field], str):
            raise ValueError(f"{field} must be text")
    for field in ("author", "editor", "translator", "container-author", "collection-editor"):
        if field not in value:
            continue
        if not isinstance(value[field], list) or any(not isinstance(name, dict) for name in value[field]):
            raise ValueError(f"{field} must be a CSL name list")
        if any(not any(isinstance(name.get(key), str) and name[key].strip() for key in ("family", "literal"))
               for name in value[field]):
            raise ValueError(f"Each {field} needs a family or literal name")
        for name in value[field]:
            for part in ("family", "given", "literal", "suffix", "dropping-particle", "non-dropping-particle"):
                if part in name and not isinstance(name[part], str):
                    raise ValueError(f"{field}.{part} must be text")
    for field in ("issued", "accessed", "available-date", "event-date", "original-date", "submitted"):
        date = value.get(field)
        if not isinstance(date, dict) or "date-parts" not in date:
            continue
        dates = date["date-parts"]
        if (not isinstance(dates, list) or not 1 <= len(dates) <= 2
                or any(not isinstance(parts, list) or not 1 <= len(parts) <= 3
                       or any(type(part) not in (str, int, float) for part in parts) for parts in dates)):
            raise ValueError(f"{field}.date-parts needs one or two dates with text or numeric components")
    return value


def parse(text, format, *, validate=True):
    """Parse exchange syntax; imports may defer metadata rejection to each item."""
    if format not in FORMATS:
        raise ValueError("format must be csl-json, bibtex, ris or endnote-xml")
    if not isinstance(text, str):
        raise ValueError("Bibliographic input must be text")
    if format == "csl-json":
        values = json.loads(text.lstrip("\ufeff"))
        if isinstance(values, dict) and "items" in values:
            values = values["items"]
        if not isinstance(values, list):
            raise ValueError("CSL-JSON must contain an array of records")
        records = [{"csl": value, "source_key": str(value.get("id", "")) if isinstance(value, dict) else "",
                    "fields": deepcopy(value)} for value in values]
    elif format == "bibtex":
        records = _parse_bibtex(text, validate=validate)
    else:
        records = {"ris": _parse_ris, "endnote-xml": _parse_endnote}[format](text)
    if validate:
        for record in records:
            record["csl"] = normalize_csl(record["csl"])
    return records


def _parse_bibtex(text, *, validate=True):
    try:
        from bibtexparser.bparser import BibTexParser
        from bibtexparser.customization import InvalidName, splitname
        from bibtexparser.latexenc import latex_to_unicode
    except ImportError as error:
        raise ValueError("BibTeX support requires the Knowledge package's bibtexparser dependency") from error
    parser = BibTexParser(common_strings=True, interpolate_strings=True, add_missing_from_crossref=True)
    parser.ignore_nonstandard_types = False
    database = parser.parse(text, partial=False)
    result = []
    for fields in database.entries:
        item_error = None
        csl = {"type": _BIB_TYPES.get(fields["ENTRYTYPE"].lower(), "document"), "id": fields["ID"]}
        for key, target in _BIB_FIELDS.items():
            if fields.get(key) and target not in csl:
                csl[target] = latex_to_unicode(fields[key])
        for key in ("author", "editor", "translator"):
            if fields.get(key):
                names = []
                try:
                    for value in _split_bib_names(fields[key]):
                        if value.startswith("{") and value.endswith("}"):
                            names.append({"literal": latex_to_unicode(value[1:-1])})
                        else:
                            parts = splitname(value)
                            names.append({target: latex_to_unicode(" ".join(parts[source]))
                                for source, target in (("first", "given"), ("last", "family"),
                                                       ("von", "non-dropping-particle"), ("jr", "suffix"))
                                if parts.get(source)})
                except InvalidName as error:
                    if validate:
                        raise
                    item_error = item_error or str(error)
                else:
                    csl[key] = names
        if fields.get("date") or fields.get("year"):
            date = fields.get("date") or fields["year"]
            month = fields.get("month", "").strip().lower()[:3]
            months = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"]
            if not fields.get("date") and month in months:
                date += f"-{months.index(month) + 1:02d}"
            csl["issued"] = _date(date)
        if "accessed" in csl:
            csl["accessed"] = _date(csl["accessed"])
        if fields.get("eprint") and fields.get("archiveprefix", "arxiv").lower() != "arxiv":
            csl.pop("arXiv", None)
        result.append({"csl": csl, "source_key": fields["ID"], "fields": fields})
        if item_error:
            result[-1]["error"] = item_error
    return result


def _split_bib_names(value):
    depth, start, index = 0, 0, 0
    while index < len(value):
        char = value[index]
        if char == "\\":
            index += 2
            continue
        depth += (char == "{") - (char == "}")
        match = re.match(r"\s+and\s+", value[index:], re.IGNORECASE) if depth == 0 else None
        if match:
            yield value[start:index].strip()
            index += match.end()
            start = index
        else:
            index += 1
    if value[start:].strip():
        yield value[start:].strip()


def _parse_ris(text):
    records, fields, tag = [], None, None
    for line_number, line in enumerate(text.lstrip("\ufeff").splitlines(), 1):
        found = re.match(r"^([A-Z0-9]{2})  - ?(.*)$", line)
        if not found:
            if line.strip() and fields is not None and tag:
                fields[tag][-1] += "\n" + line
            elif line.strip():
                raise ValueError(f"RIS line {line_number}: expected a two-character tag")
            continue
        tag, value = found.groups()
        if tag == "TY":
            if fields is not None:
                raise ValueError(f"RIS line {line_number}: previous reference is missing ER")
            fields = {}
        elif fields is None:
            raise ValueError(f"RIS line {line_number}: expected TY before reference fields")
        if tag == "ER":
            records.append(_ris_record(fields))
            fields, tag = None, None
        else:
            fields.setdefault(tag, []).append(value)
    if fields is not None:
        raise ValueError("The last RIS reference is missing ER")
    return records


def _ris_record(fields):
    csl = {"type": _RIS_TYPES.get(fields["TY"][0], "document")}
    for tag, target in _RIS_FIELDS.items():
        if fields.get(tag) and target not in csl:
            csl[target] = "\n".join(fields[tag]).strip()
    for tags, target in ((["AU", "A1"], "author"), (["A2", "ED"], "editor")):
        values = next((fields[tag] for tag in tags if fields.get(tag)), [])
        if values:
            csl[target] = [_name(value) for value in values]
    if "PY" in fields or "Y1" in fields or "DA" in fields:
        csl["issued"] = _date((fields.get("PY") or fields.get("Y1") or fields["DA"])[0])
    if "Y2" in fields:
        csl["accessed"] = _date(fields["Y2"][0])
    if fields.get("SP"):
        csl["page"] = fields["SP"][0] + ("-" + fields["EP"][0] if fields.get("EP") else "")
    if fields.get("SN"):
        serial = fields["SN"][0]
        csl["ISBN" if len(re.sub(r"[^0-9Xx]", "", serial)) in {10, 13} else "ISSN"] = serial
    if fields.get("KW"):
        csl["keyword"] = "; ".join(fields["KW"])
    if fields.get("ID"):
        csl["id"] = fields["ID"][0]
    return {"csl": csl, "source_key": str(csl.get("id", "")), "fields": fields}


def _xml_text(element, path):
    item = element.find(path)
    return "".join(item.itertext()).strip() if item is not None else ""


def _parse_endnote(text):
    root = ET.fromstring(text.lstrip("\ufeff"))
    records = root.findall(".//record") if root.tag != "record" else [root]
    result = []
    for record in records:
        ref_type = record.find("ref-type")
        csl = {"type": _ENDNOTE_TYPES.get(_xml_text(record, "ref-type"), "document")}
        if ref_type is not None and not _xml_text(record, "ref-type"):
            csl["type"] = next((value for key, value in _ENDNOTE_TYPES.items()
                               if ref_type.get("name", "").lower() == value), "document")
        for path, key in _ENDNOTE_FIELDS.items():
            if value := _xml_text(record, path):
                csl[key] = value
        for path, key in (("contributors/authors/author", "author"),
                          ("contributors/secondary-authors/author", "editor"),
                          ("contributors/translated-authors/author", "translator")):
            names = [_name("".join(item.itertext())) for item in record.findall(path)]
            if names:
                csl[key] = names
        year, date = _xml_text(record, "dates/year"), _xml_text(record, "dates/pub-dates/date")
        if year or date:
            csl["issued"] = _date(date if date.startswith(year) and year else year or date)
        if url := _xml_text(record, "urls/related-urls/url"):
            csl["URL"] = url
        keywords = ["".join(item.itertext()) for item in record.findall("keywords/keyword")]
        if keywords:
            csl["keyword"] = "; ".join(keywords)
        source_key = _xml_text(record, "rec-number")
        if source_key:
            csl["id"] = source_key
        result.append({"csl": csl, "source_key": source_key,
                       "fields": {"xml": ET.tostring(record, encoding="unicode")}})
    return result


def render(records, format):
    """Records carry CSL and the stable citation_key assigned by the owner."""
    if format not in FORMATS:
        raise ValueError("format must be csl-json, bibtex, ris or endnote-xml")
    records = list(records)
    if format == "csl-json":
        content = json.dumps([{**record["csl"], "id": record["citation_key"],
                               "citation-key": record["citation_key"]} for record in records],
                             ensure_ascii=False, indent=2) + "\n"
    else:
        content = {"bibtex": _render_bibtex, "ris": _render_ris, "endnote-xml": _render_endnote}[format](records)
    return {"format": format, "media_type": MEDIA_TYPES[format], "filename": "references." + EXTENSIONS[format],
            "record_count": len(records), "text": content}


def _tex(value):
    escapes = {"\\": r"\textbackslash{}", "{": r"\{", "}": r"\}", "&": r"\&", "%": r"\%",
               "$": r"\$", "#": r"\#", "_": r"\_", "~": r"\textasciitilde{}", "^": r"\textasciicircum{}"}
    return "".join(escapes.get(char, char) for char in str(value))


def _original_fields(record, format):
    imports = record.get("object", {}).get("metadata", {}).get("bibliography", {}).get("imports", [])
    return next((source.get("fields", {}) for source in reversed(imports) if source["format"] == format), {})


def _render_bibtex(records):
    output = []
    types = {value: key for key, value in _BIB_TYPES.items()}
    types.update({"chapter": "incollection", "paper-conference": "inproceedings", "thesis": "phdthesis"})
    for record in records:
        csl = record["csl"]
        mapped = set(_BIB_FIELDS) | {"ENTRYTYPE", "ID", "author", "editor", "translator", "date", "year",
                                     "month", "crossref", "archiveprefix"}
        fields = {key: value for key, value in _original_fields(record, "bibtex").items() if key not in mapped}
        for key, target in _BIB_FIELDS.items():
            if target in csl and key != "booktitle":
                fields[key] = _tex(date_text(csl[target]) if target == "accessed" else csl[target])
        if csl["type"] in {"chapter", "paper-conference"} and fields.get("journal"):
            fields["booktitle"] = fields.pop("journal")
        for key in ("author", "editor", "translator"):
            if csl.get(key):
                fields[key] = " and ".join("{" + _tex(name["literal"]) + "}" if name.get("literal")
                    else _tex(name_text(name)) for name in csl[key])
        if csl.get("issued"):
            fields["date"] = _tex(date_text(csl["issued"]))
            if re.match(r"^\d{4}", fields["date"]):
                fields["year"] = fields["date"][:4]
        if csl.get("arXiv"):
            fields["archiveprefix"] = "arXiv"
        output.append("@" + types.get(csl["type"], "misc") + "{" + record["citation_key"] + ",\n"
            + ",\n".join("  " + key + " = {" + value + "}" for key, value in fields.items()) + "\n}")
    return "\n\n".join(output) + ("\n" if output else "")


def _render_ris(records):
    output = []
    types = {value: key for key, value in _RIS_TYPES.items()}
    types["article-journal"] = "JOUR"
    for record in records:
        csl = record["csl"]
        lines = ["TY  - " + types.get(csl["type"], "GEN"), "ID  - " + record["citation_key"]]
        mapped = set(_RIS_FIELDS) | {"TY", "ER", "ID", "AU", "A1", "A2", "ED", "PY", "Y1", "DA",
                                     "Y2", "SP", "EP", "SN", "KW"}
        for tag, values in _original_fields(record, "ris").items():
            if tag not in mapped:
                lines.extend(tag + "  - " + value.replace("\n", "\n      ") for value in values)
        seen = set()
        for tag, key in _RIS_FIELDS.items():
            if csl.get(key) and key not in seen:
                lines.append(tag + "  - " + str(csl[key]).replace("\r", "").replace("\n", "\n      "))
                seen.add(key)
        for key, tag in (("author", "AU"), ("editor", "A2")):
            lines.extend(tag + "  - " + name_text(name) for name in csl.get(key, []))
        for key, tag in (("issued", "PY"), ("accessed", "Y2")):
            if csl.get(key):
                lines.append(tag + "  - " + date_text(csl[key]).replace("-", "/"))
        if csl.get("page"):
            pages = str(csl["page"]).split("-", 1)
            lines.append("SP  - " + pages[0])
            if len(pages) > 1:
                lines.append("EP  - " + pages[1])
        for key in ("ISBN", "ISSN"):
            if csl.get(key):
                lines.append("SN  - " + csl[key])
        lines.extend("KW  - " + word.strip() for word in str(csl.get("keyword", "")).split(";") if word.strip())
        output.append("\n".join(lines) + "\nER  - \n")
    return "\n".join(output)


def _render_endnote(records):
    root = ET.Element("xml")
    children = ET.SubElement(root, "records")
    types = {value: key for key, value in _ENDNOTE_TYPES.items()}
    for record in records:
        csl = record["csl"]
        original = _original_fields(record, "endnote-xml").get("xml")
        item = ET.fromstring(original) if original else ET.Element("record")
        children.append(item)
        for path in [*_ENDNOTE_FIELDS, "rec-number", "ref-type", "contributors/authors/author",
                     "contributors/secondary-authors/author", "contributors/translated-authors/author",
                     "dates/year", "dates/pub-dates/date", "urls/related-urls/url", "keywords/keyword"]:
            parent_path, _, name = path.rpartition("/")
            parent = item.find(parent_path) if parent_path else item
            if parent is not None:
                for existing in parent.findall(name):
                    parent.remove(existing)
        ET.SubElement(item, "rec-number").text = record["citation_key"]
        ET.SubElement(item, "ref-type", {"name": csl["type"]}).text = types.get(csl["type"], "31")

        def put(path, value):
            parent = item
            parts = path.split("/")
            for part in parts[:-1]:
                child = parent.find(part)
                parent = child if child is not None else ET.SubElement(parent, part)
            ET.SubElement(parent, parts[-1]).text = str(value)

        for path, key in _ENDNOTE_FIELDS.items():
            if csl.get(key):
                put(path, csl[key])
        for path, key in (("contributors/authors/author", "author"),
                          ("contributors/secondary-authors/author", "editor"),
                          ("contributors/translated-authors/author", "translator")):
            for name in csl.get(key, []):
                put(path, name_text(name))
        if csl.get("issued"):
            value = date_text(csl["issued"])
            put("dates/year", value[:4] if re.match(r"^\d{4}", value) else value)
            put("dates/pub-dates/date", value)
        if csl.get("URL"):
            put("urls/related-urls/url", csl["URL"])
        for word in str(csl.get("keyword", "")).split(";"):
            if word.strip():
                put("keywords/keyword", word.strip())
    ET.indent(root)
    return ET.tostring(root, encoding="unicode", xml_declaration=True) + "\n"
