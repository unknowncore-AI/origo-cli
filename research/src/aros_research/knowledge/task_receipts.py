import json

from ._storage import encoded, identity


def saved(knowledge, native_task_id):
    row = knowledge.db.execute("SELECT cancellation_json,outcome_json FROM knowledge_tasks WHERE task_id=:task",
                               {"task": native_task_id}).fetchone()
    if row is None:
        return None
    outcome = json.loads(row["outcome_json"]) if row["outcome_json"] else None
    return preparation_receipt(row, outcome)


def preparation_receipt(row, outcome):
    if row["cancellation_json"]:
        return json.loads(row["cancellation_json"])
    return outcome if outcome and outcome.get("native_created") is False else None


def reject(knowledge, task, error, check):
    from .task_cancellation import pending
    from .tasks import now

    check()
    native = task["task_id"]
    logical = knowledge.db.execute("SELECT task_id FROM knowledge_agent_tasks WHERE current_task_id=:native",
                                   {"native": native}).fetchone()
    task_id = logical["task_id"] if logical else native
    with knowledge._transaction(native, owners=(("knowledge-task", task_id),)):
        previous = saved(knowledge, native)
        if previous is not None:
            return True
        if pending(knowledge, native) is not None:
            return False
        row = knowledge.db.execute("SELECT outcome_json,acknowledged FROM knowledge_tasks WHERE task_id=:task",
                                   {"task": native}).fetchone()
        if row["outcome_json"] or row["acknowledged"]:
            return False
        result = {"task_id": task_id, "run_id": None, "planned_run_id": task["run_id"],
                  "status": "failed", "native_created": False,
                  "receipt_id": identity([task_id, "result", native]),
                  "error": {"code": "preparation_rejected", "message": str(error), "retryable": False},
                  "result_ref": None, "result": None, "waiting_reason": None,
                  "pending_input_count": knowledge.tasks()._pending_input_count(native)}
        knowledge.db.execute("UPDATE knowledge_tasks SET outcome_json=:result WHERE task_id=:task",
                             {"task": native, "result": encoded(result)})
        if logical:
            knowledge.db.execute("""UPDATE knowledge_agent_tasks SET result_json=:result,updated_at=:now
                WHERE task_id=:task AND current_task_id=:native AND result_json IS NULL""",
                {"task": task_id, "native": native, "result": encoded(result), "now": now()})
    return True


def publish(knowledge, native_task_id):
    from .tasks import now

    with knowledge._submission_lock(native_task_id) as check:
        result = saved(knowledge, native_task_id)
        if result is None:
            raise KeyError(native_task_id)
        if result["result_ref"] is None:
            task = knowledge.get_task(native_task_id)
            record = {"schema_version": 1, **{key: value for key, value in result.items() if key != "result_ref"}}
            published = knowledge.universe.publish(command_id="knowledge-task-receipt:" + result["receipt_id"],
                scope=task["spec"]["scope"], kind="knowledge_task_receipt",
                title=result["status"].capitalize() + " Knowledge task " + result["task_id"],
                text=encoded(record), media_type="application/json",
                metadata={"task_id": result["task_id"], "status": result["status"], "native_created": False,
                          "planned_run_id": result["planned_run_id"]})
            check()
            result = {**result, "result_ref": published["ref"]}
            column = "cancellation_json" if result["status"] == "cancelled" else "outcome_json"
            with knowledge.db.transaction(write=True, owner=("knowledge-task", result["task_id"])):
                knowledge.db.execute(f"UPDATE knowledge_tasks SET {column}=:result WHERE task_id=:task",
                    {"task": native_task_id, "result": encoded(result)})
                if result["status"] != "cancelled":
                    knowledge.db.execute("UPDATE knowledge_tasks SET result_ref_json=:ref WHERE task_id=:task",
                        {"task": native_task_id, "ref": encoded(result["result_ref"])})
                updated = knowledge.db.execute("""UPDATE knowledge_agent_tasks SET result_json=:result,updated_at=:now
                    WHERE task_id=:task AND current_task_id=:native""",
                    {"task": result["task_id"], "native": native_task_id, "result": encoded(result), "now": now()}).rowcount
                if updated:
                    knowledge.tasks()._event(result["task_id"], "result", result, native_task_id)
        return {**result, "snapshot": None}
