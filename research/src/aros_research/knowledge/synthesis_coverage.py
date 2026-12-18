"""Reading coverage derived from completed original-source stages, not loading."""
import json

from ..storage.sql import json_int, json_text


def interpretation_manifest(manifest):
    materials = []
    for item in manifest.get("materials", []):
        coverage = item.get("coverage") or {}
        if coverage.get("basis") == "selected_parsed_text" and "reading_complete" in coverage:
            coverage = {key: value for key, value in coverage.items() if key not in {"reading_complete", "represented_chars"}}
            if coverage.get("sections_complete") is True and isinstance(coverage.get("total_chars"), int):
                coverage["represented_chars"] = coverage["total_chars"]
            coverage["status"] = ("complete" if coverage.get("sections_complete") is True
                                  and coverage.get("overview_complete") is True else "partial")
            item = {**item, "coverage": coverage}
        materials.append(item)
    return {**manifest, "materials": materials}


def reading_manifest(db, key, request, manifest, stages):
    if request.get("version", 1) < 2:
        return interpretation_manifest(manifest)
    materials = manifest.get("materials", [])
    selected = {item["id"]: item for item in materials
                if (item.get("coverage") or {}).get("basis") == "selected_parsed_text"}
    if not selected:
        return manifest
    ranges = {ident: [] for ident in selected}
    if any(stage["level"] == 0 and stage["processed"] for stage in stages):
        # Project only source identities and ranges. Completed interpretation
        # bodies and the other stages' native inputs stay out of polling reads.
        entries = ("jsonb_array_elements(CAST(s.inputs_json AS jsonb))" if db.dialect == "postgresql"
                   else "json_each(s.inputs_json)")
        fields = {
            "material_id": json_text(db.dialect, "i.value", "material_id"),
            "material_ref": json_text(db.dialect, "i.value", "material_ref"),
            "representation_ref": json_text(db.dialect, "i.value", "representation_ref"),
            "span_start": json_int(db.dialect, "i.value", "source_range", "start"),
            "span_end": json_int(db.dialect, "i.value", "source_range", "end"),
        }
        columns = ",".join(f"{expression} AS {name}" for name, expression in fields.items())
        basis = json_text(db.dialect, "i.value", "basis")
        rows = db.execute(f"""SELECT {columns} FROM knowledge_synthesis_stages s CROSS JOIN {entries} AS i
            WHERE s.task_key=:key AND s.level=0 AND s.output_json IS NOT NULL AND {basis}='parsed_source'
            ORDER BY {fields['material_id']},{fields['span_start']},{fields['span_end']}""", {"key": key})
        for row in rows:
            material = selected.get(row["material_id"])
            if (material is not None and row["material_ref"] and row["representation_ref"]
                    and json.loads(row["material_ref"]) == material["material_ref"]
                    and json.loads(row["representation_ref"]) == material["representation_ref"]
                    and type(row["span_start"]) is int and type(row["span_end"]) is int
                    and 0 <= row["span_start"] <= row["span_end"] <= material["coverage"]["total_chars"]):
                ranges[row["material_id"]].append((row["span_start"], row["span_end"]))
    projected = []
    for item in materials:
        if item["id"] in selected:
            represented, through = 0, 0
            for start, end in ranges[item["id"]]:
                represented += max(0, end - max(start, through))
                through = max(through, end)
            complete = represented == item["coverage"]["total_chars"]
            item = {**item, "coverage": {**item["coverage"], "represented_chars": represented,
                    "reading_complete": complete, "status": "complete" if complete else "partial"}}
        projected.append(item)
    return {**manifest, "materials": projected}
