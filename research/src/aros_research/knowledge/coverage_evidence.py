"""Check immutable material bindings without judging research conclusions."""
from __future__ import annotations

import base64
import re
from urllib.parse import urlsplit

from ._storage import encoded
from .client import UniverseNotFound
from .material_identity import matches, observed, url_identifiers


class Evidence:
    def __init__(self, universe, scope):
        self.universe, self.scope = universe, scope
        self.objects = {}

    def object(self, ref):
        key = encoded(ref)
        if key not in self.objects:
            self.objects[key] = self.universe.read(ref, scope=self.scope, limit=1)["object"]
        return self.objects[key]

    def quote(self, ref, quote):
        expected, start = quote["text"].encode("utf-8"), quote["offset"]
        if start + len(expected) > self.object(ref)["size_bytes"]:
            return False
        offset = 0
        while offset < len(expected):
            page = self.universe.read(ref, scope=self.scope, offset=start + offset,
                                      limit=min(65536, len(expected) - offset))
            data = base64.b64decode(page["data_base64"], validate=True)
            if not data or data != expected[offset:offset + len(data)]:
                return False
            offset += len(data)
        return True

    def source(self, material_ref, representation_ref):
        raw = self.object(material_ref)
        if raw["kind"] != "material":
            return raw, None, "not_original_material"
        if representation_ref is None:
            return raw, None, None
        parsed = self.object(representation_ref)
        if representation_ref == material_ref:
            if raw["media_type"].split(";")[0] == "text/plain":
                return raw, raw, None
            return raw, parsed, "source_text_unverified"
        parsing = parsed.get("metadata", {}).get("parsing", {})
        if (parsed["kind"] != "representation" or not parsing.get("parser", {}).get("fingerprint")
                or material_ref not in [source.get("ref") for source in parsed.get("sources", [])]):
            return raw, parsed, "representation_not_bound_to_original"
        return raw, parsed, None

    def material(self, requirement, item):
        gaps = []
        try:
            raw, parsed, issue = self.source(item["material_ref"], item.get("representation_ref"))
        except UniverseNotFound:
            return {"material_ref": item["material_ref"], "status": "unverified",
                    "gaps": ["material_or_representation_not_readable"]}
        if issue:
            gaps.append(issue)
        facts = observed(raw, parsed if not issue else None)
        if requirement.get("material_ref") and requirement["material_ref"] != raw["ref"]:
            gaps.append("material_version_mismatch")
        for expected in requirement.get("identifiers", []):
            own = [value for value in facts["identifiers"] if value["scheme"] == expected["scheme"]]
            clean = lambda value: {key: value[key] for key in ("scheme", "value")}
            if not any(matches(expected, clean(value)) for value in own):
                gaps.append("identity_unverified:" + expected["scheme"] + ":" + expected["value"])
            # A resolver URL cannot override contradictory document front matter.
            declared = [value for value in own if value["origin"] != "retrieval_final_url"]
            if declared and not any(matches(expected, clean(value)) for value in declared):
                gaps.append("source_identity_conflict:" + expected["scheme"])
        if requirement.get("title"):
            normalize = lambda text: " ".join((text or "").casefold().split())
            if normalize(facts["title"]) != normalize(requirement["title"]):
                gaps.append("document_title_unverified")
        if requirement.get("source_urls") and not set(requirement["source_urls"]).intersection(facts["source_urls"]):
            gaps.append("requested_source_url_missing")
        domains = {urlsplit(url).hostname for url in facts["source_urls"]}
        if requirement.get("source_domains") and not domains.intersection(requirement["source_domains"]):
            gaps.append("requested_source_domain_missing")
        content = requirement.get("content", "text")
        parsing = (parsed or {}).get("metadata", {}).get("parsing", {})
        if content in {"text", "full_text"}:
            if parsed is None or (parsed != raw and parsing.get("status") not in {"ready", "partial"}):
                gaps.append("source_text_unavailable")
            if not item.get("quotes"):
                gaps.append("source_quote_missing")
        if content == "full_text":
            if parsed != raw and (parsing.get("status") != "ready" or parsing.get("coverage", {}).get("truncated")):
                gaps.append("extraction_incomplete")
            if item.get("content_scope") != "full_text":
                gaps.append("full_text_scope_unestablished")
        for quote in item.get("quotes", []):
            if parsed is None or issue or not self.quote(item["representation_ref"], quote):
                gaps.append("source_quote_mismatch")
                break
        return {"material_ref": raw["ref"], "representation_ref": item.get("representation_ref"),
                "status": "unverified" if gaps else "verified", "gaps": gaps,
                "identity": {key: facts[key] for key in ("identifiers", "title", "identity_basis", "source_urls")},
                "extraction_status": parsing.get("status"),
                "content_scope": item.get("content_scope", "unknown"),
                "content_scope_basis": "researcher_reported"}

    def relation(self, requirement_id, item, verified):
        result = {**item, "status": "unverified", "predicate_basis": "researcher_reported"}
        if (encoded(item["source_material_ref"]) not in verified.get(requirement_id, set())
                or encoded(item["target_material_ref"]) not in verified.get(item["target_requirement_id"], set())):
            return {**result, "reason": "relation_endpoint_not_bound_to_requirement"}
        raw, parsed, issue = self.source(item["source_material_ref"], item["representation_ref"])
        if issue or parsed is None:
            return {**result, "reason": issue or "relation_source_missing"}
        facts = observed(raw, parsed)
        target = self.object(item["target_material_ref"])
        # The target's own identifiers come from the already checked material binding.
        target_facts = self.material_facts[encoded(target["ref"])]
        target_ids = target_facts["identifiers"]
        if "link_index" in item:
            link = next((value for value in facts["links"] if value["index"] == item["link_index"]), None)
            if link and any(matches({key: expected[key] for key in ("scheme", "value")}, actual)
                            for expected in target_ids for actual in url_identifiers(link["url"])):
                return {**result, "status": "source_link_verified", "source_link": link}
            return {**result, "reason": "source_link_does_not_identify_target"}
        quote = item["quote"]
        if not self.quote(item["representation_ref"], quote):
            return {**result, "reason": "source_quote_mismatch"}
        for expected in target_ids:
            # This checks an exact source mention, not the meaning of the predicate.
            value = expected["value"]
            if expected["scheme"] in {"url", "doi", "arxiv", "isbn"} and re.search(
                    r"(?<![\w./-])" + re.escape(value) + r"(?![\w./-])", quote["text"], re.I):
                return {**result, "status": "source_mention_verified"}
        return {**result, "reason": "source_quote_does_not_identify_target"}

    def evaluate(self, requirements, assessments):
        records, verified = {}, {}
        self.material_facts = {}
        for requirement in requirements:
            ident = requirement["id"]
            assessment = assessments.get(ident)
            if assessment is None:
                continue
            materials = [self.material(requirement, item) for item in assessment.get("materials", [])]
            records[ident] = {**assessment, "verification": {"materials": materials, "relations": []}}
            verified[ident] = {encoded(item["material_ref"]) for item in materials if item["status"] == "verified"}
            for item in materials:
                if item["status"] == "verified":
                    self.material_facts[encoded(item["material_ref"])] = item["identity"]
        gaps = []
        for requirement in requirements:
            ident = requirement["id"]
            record = records.get(ident)
            failures = []
            if record is None:
                failures.append(("unassessed", "No material assessment has been recorded."))
            else:
                if record["status"] != "addressed":
                    failures.append((record["status"], record["reason"]))
                if not verified.get(ident):
                    failures.append(("material_evidence_missing", "No acquired material passes the requested source, identity, content and quote checks."))
                relation_checks = [self.relation(ident, item, verified) for item in record.get("relations", [])]
                record["verification"]["relations"] = relation_checks
                missing = []
                for relation in requirement.get("relations", []):
                    if not any(check["predicate"] == relation["predicate"]
                               and check["target_requirement_id"] == relation["target_requirement_id"]
                               and check["status"] != "unverified" for check in relation_checks):
                        missing.append(relation)
                        failures.append(("relation_evidence_missing", "Missing source reference for " + relation["predicate"] + " -> " + relation["target_requirement_id"]))
                record["verification"]["status"] = "verified" if verified.get(ident) and not missing else "incomplete"
                for material in record["verification"]["materials"]:
                    if not verified.get(ident):
                        failures.extend((code.split(":", 1)[0], code) for code in material["gaps"])
            gaps.extend({"requirement_id": ident, "code": code, "reason": reason} for code, reason in dict.fromkeys(failures))
        return {"assessments": list(records.values()), "unresolved_gaps": gaps,
                "status": "unassessed" if not assessments else "incomplete" if gaps else "evidenced"}
