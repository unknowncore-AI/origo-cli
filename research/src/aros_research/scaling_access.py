"""Continue a finite contribution through its original research owner."""
from .loop_work import check, coordinate
from .support_parent import admit_continuation


def continue_task(application, service, task_id, payload, command_id):
    if set(payload) - {"text", "branches", "context", "context_files", "materials"}:
        raise ValueError("Scaling follow-up accepts text, optional branches and additional source materials")
    owner = service.identity(task_id)
    session_id = owner["parent"].get("session_id")
    if not session_id:
        raise ValueError("Scaling needs its owning research Session")
    with application.service() as research, coordinate(research, session_id):
        if not service.has_continuation(task_id, command_id):
            admit_continuation(application, research, "ttcs", task_id, session_id, owner["parent"].get("loop_id"))
        result = service.continue_task(task_id, command_id=command_id, **payload)
        check(research, session_id)
    application.wake(session_id)
    application.wake(None)
    return result
