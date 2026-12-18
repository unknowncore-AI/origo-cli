"""Replan replacement extraction ranges in the existing batch dependency tree."""
import json

from aros_research.ttcs._runs import encode


RETIRED = "source_refresh_superseded"


def retired(row):
    value = row["recovery"]
    return bool(value and json.loads(value).get("reason") == RETIRED)


def replan(memory, job, batch, db):
    rows = memory._batch_rows(job["job_id"], metadata_only=True, db=db)
    by_id = {row["batch_id"]: row for row in rows}
    changed = {item["batch"] for item in batch["inputs"] if "batch" in item and "start" in item
               and item.get("source_run_id") != by_id[item["batch"]]["output_run_id"]}
    origin = batch
    # Capacity splits can contain only part of a replacement. Return to the
    # family that originally partitioned that dependency before planning anew.
    while origin["parent_id"]:
        parent = by_id[origin["parent_id"]]
        if not any(item.get("batch") in changed for item in parent["inputs"]):
            break
        origin = parent
    family = [row for row in rows if not retired(row) and row["module"] == origin["module"]
              and row["parent_id"] == origin["parent_id"] and row["level"] == origin["level"]]
    inputs = [{"batch": key, "source_run_id": by_id[key]["output_run_id"]}
              for key in dict.fromkeys(item["batch"] for row in family for item in row["inputs"])]
    if any(by_id[item["batch"]]["output"] is None for item in inputs):
        return False
    memory._invalidate_batches(db, job["job_id"], [row["batch_id"] for row in family])
    _family(memory, job, db, rows, origin, inputs)
    return True


def _retire(memory, job_id, db, rows, selected):
    selected = set(selected)
    while True:
        descendants = {row["batch_id"] for row in rows if row["parent_id"] in selected}
        if descendants <= selected:
            break
        selected.update(descendants)
    for ident in selected:
        db.execute("""UPDATE long_memory_batches SET split=1,output=NULL,error=NULL,recovery=:recovery
            WHERE job_id=:job AND batch_id=:batch""",
            {"job": job_id, "batch": ident, "recovery": encode({"reason": RETIRED})})


def _family(memory, job, db, rows, origin, inputs):
    request, module = job["request"], origin["module"]
    family = sorted((row for row in rows if row["module"] == module and row["parent_id"] == origin["parent_id"]
                     and row["level"] == origin["level"]), key=lambda row: row["position"])
    ceiling = min(row["output_limit"] for row in family)
    groups = memory._pack(request, module, inputs, ceiling, "merge", {}, origin["input_limit"], db=db)
    # Old downstream layouts name the old frontier. They will be rebuilt from
    # the replacement frontier; any native prefixes remain in their own rows.
    _retire(memory, job["job_id"], db, rows,
            [row["batch_id"] for row in rows if row["module"] == module
             and row["parent_id"] == origin["parent_id"] and row["level"] > origin["level"]]
            + [row["batch_id"] for row in family[len(groups):]])
    for index, group in enumerate(groups):
        if index >= len(family):
            position = max(row["position"] for row in family) + 1 + index - len(family)
            fresh = memory._batch_row(module, origin["level"], position, "merge", group, ceiling,
                                      origin["parent_id"], origin["input_limit"])
            memory._save_batches(db, job["job_id"], [fresh])
            continue
        row = family[index]
        db.execute("UPDATE long_memory_batches SET inputs=:inputs,output=NULL WHERE job_id=:job AND batch_id=:batch",
                   {"inputs": encode(group), "job": job["job_id"], "batch": row["batch_id"]})
        if row["split"] and not retired(row):
            children = [child for child in rows if child["parent_id"] == row["batch_id"] and child["level"] == 0]
            if children:
                _family(memory, job, db, rows, children[0], group)
        elif retired(row):
            db.execute("UPDATE long_memory_batches SET split=0,recovery=NULL,error=NULL WHERE job_id=:job AND batch_id=:batch",
                       {"job": job["job_id"], "batch": row["batch_id"]})
