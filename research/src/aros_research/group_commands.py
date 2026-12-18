"""Human Group input and durable fan-out to the existing Session owners.

Construct outside a transaction. Worker startup/ticks call pending_controls()
then advance_control(id); messages use the existing Session reply ledger and
pending_sessions(). A recorded control means Session intent was saved, not
that every executing process has stopped.
"""
import json

from .core.store import encode, identity, now
from .spirit.communication import validate_actor
from .ttcs import Conflict


class GroupCommands:
    def __init__(self, service):
        self.service = service
        self.store, self.db = service.store, service.db

    @staticmethod
    def _targets(group, targets):
        members = {row["session_id"] for row in group["members"]}
        if targets is None:
            return sorted(members)
        if not isinstance(targets, list) or not targets or any(not isinstance(item, str) for item in targets):
            raise ValueError("targets must be a nonempty list of member Session ids")
        if len(set(targets)) != len(targets) or not set(targets) <= members:
            raise ValueError("targets must be distinct current Group members")
        return sorted(targets)

    def message(self, group_id, *, text, targets=None, recipient=None, command_id=None):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("message text must be nonempty")
        if recipient is not None:
            validate_actor(recipient)
        request = dict(group_id=group_id, text=text, targets=targets, recipient=recipient)
        from .human_identity import current_user_id
        human_id = current_user_id()
        if human_id is not None:
            request["human_user_id"] = human_id
        with self.service.organization.member_transaction(group_id, command_id=command_id):
            replay_request = request
            if command_id and human_id is not None:
                old = self.store.one("SELECT operation,request,result FROM research_commands WHERE id=:id", {"id": command_id})
                legacy = {key: value for key, value in request.items() if key != "human_user_id"}
                if old and old["operation"] == "group_message" and old["request"] == encode(legacy):
                    # Before identity entered the command, delivered messages retained its author.
                    previous = self.store.require("research_group_messages", json.loads(old["result"])["id"])
                    deliveries = json.loads(previous["deliveries"])
                    if all(self.store.require("research_messages", row["message_id"])["human_user_id"] in (None, human_id)
                           for row in deliveries if row.get("message_id")):
                        replay_request = legacy
            saved = self.store.replay(command_id, "group_message", replay_request)
            if saved:
                ident = saved["id"]
            else:
                group = self.service.organization.group(group_id)
                selected = self._targets(group, targets)
                ident, stamp = identity("group_message"), now()
                origin = {"group_id": group_id, "group_revision": group["revision"], "group_message_id": ident}
                content = [{"type": "text", "text": "Human message to this research Group:\n" + encode(origin)},
                           {"type": "text", "text": text}]
                deliveries = []
                for session_id in selected:
                    try:
                        self.service.lifecycle.ensure_active("session", session_id)
                    except Conflict as error:
                        deliveries.append({"session_id": session_id, "status": "rejected", "error": str(error),
                                           "message_id": None, "reply_state": "rejected", "run_id": None})
                        continue
                    mid = self.store.message(session_id, "human", content, recipient=recipient, kind="group_message")
                    self.service._deliver_message(mid)
                    # Input and its reply obligation commit together, including idle members.
                    self.db.execute("INSERT INTO research_replies(message_id,session_id,created_at) VALUES(:message,:session,:created)",
                                    {"message": mid, "session": session_id, "created": stamp})
                    deliveries.append({"session_id": session_id, "message_id": mid})
                self.db.execute("""INSERT INTO research_group_messages
                    (id,group_id,group_revision,text,recipient,deliveries,created_at)
                    VALUES(:id,:group,:revision,:text,:recipient,:deliveries,:created)""",
                    {"id": ident, "group": group_id, "revision": group["revision"], "text": text,
                     "recipient": recipient, "deliveries": encode(deliveries), "created": stamp})
                self.store.remember(command_id, "group_message", request, {"id": ident})
        return self.message_receipt(ident)

    def message_receipt(self, message_id):
        row = self.store.require("research_group_messages", message_id)
        row["deliveries"] = json.loads(row["deliveries"])
        for delivery in row["deliveries"]:
            if delivery.get("status") == "rejected":
                continue
            reply = self.store.one("SELECT state,run_id FROM research_replies WHERE message_id=:message", {"message": delivery["message_id"]})
            delivery.update(reply_state=reply["state"], run_id=reply["run_id"])
        return row

    def control(self, group_id, *, action, targets=None, instruction="", command_id=None):
        if action not in {"pause", "resume", "retry", "cancel"}:
            raise ValueError("Group control supports pause, resume, retry and cancel")
        if not isinstance(instruction, str) or (instruction and action != "retry"):
            raise ValueError("instruction is optional text for retry only")
        request = dict(group_id=group_id, action=action, targets=targets, instruction=instruction)
        with self.service.organization.member_transaction(group_id, command_id=command_id):
            saved = self.store.replay(command_id, "group_control", request)
            if saved:
                ident = saved["id"]
            else:
                group = self.service.organization.group(group_id)
                selected = self._targets(group, targets)
                ident = identity("group_control")
                self.db.execute("""INSERT INTO research_group_controls
                    (id,group_id,group_revision,action,instruction,created_at) VALUES(:id,:group,:revision,:action,:instruction,:created)""",
                    {"id": ident, "group": group_id, "revision": group["revision"], "action": action, "instruction": instruction, "created": now()})
                self.db.executemany("INSERT INTO research_group_control_deliveries(control_id,session_id) VALUES(:control,:session)",
                                    [{"control": ident, "session": sid} for sid in selected])
                self.store.remember(command_id, "group_control", request, {"id": ident})
        return self.advance_control(ident)

    def advance_control(self, control_id):
        command = self.store.require("research_group_controls", control_id)
        pending = self.store.all("""SELECT session_id FROM research_group_control_deliveries
            WHERE control_id=:control AND status='pending' ORDER BY session_id""", {"control": control_id})
        for row in pending:
            sid = row["session_id"]
            earlier = self.store.one("""SELECT d.control_id FROM research_group_control_deliveries d
                JOIN research_group_controls c ON c.id=d.control_id
                WHERE d.session_id=:session AND d.status='pending' AND c.seq<:seq LIMIT 1""", {"session": sid, "seq": command["seq"]})
            if earlier:
                continue
            # This identity also closes a crash after Session commit but before receipt save.
            key = f"group-control:{control_id}:{sid}"
            receipt, error = None, None
            try:
                if command["action"] == "retry":
                    result = self.service.retry_step(sid, instruction=command["instruction"], command_id=key)
                else:
                    result = getattr(self.service, command["action"])(sid, command_id=key)
                status = "recorded"
                receipt = {"session_id": sid, "session_status": result["status"]}
            except (ValueError, KeyError) as failure:
                status, error = "rejected", str(failure)
            except Exception as failure:
                # A failed transport/read after commit may already have taken effect.
                # Keep the same command pending, never invent an unsuccessful execution.
                status, error = "pending", f"{type(failure).__name__}: {failure}"
            with self.store.transaction(sid):
                self.db.execute("""UPDATE research_group_control_deliveries SET status=:status,error=:error,receipt=:receipt
                    WHERE control_id=:control AND session_id=:session AND status='pending'""",
                    {"status": status, "error": error, "receipt": encode(receipt) if receipt else None, "control": control_id, "session": sid})
        return self.control_receipt(control_id)

    def control_receipt(self, control_id):
        row = self.store.require("research_group_controls", control_id)
        deliveries = self.store.all("""SELECT session_id,status,error,receipt FROM research_group_control_deliveries
            WHERE control_id=:control ORDER BY session_id""", {"control": control_id})
        for delivery in deliveries:
            delivery["receipt"] = json.loads(delivery["receipt"]) if delivery["receipt"] else None
        statuses = {item["status"] for item in deliveries}
        row["status"] = ("pending" if "pending" in statuses else "recorded" if statuses == {"recorded"}
                         else "rejected" if statuses == {"rejected"} else "partial")
        row["deliveries"] = deliveries
        return row

    def pending_controls(self, *, limit=100):
        self._page(0, limit)
        return [row["id"] for row in self.store.all("""SELECT c.id FROM research_group_controls c
            WHERE EXISTS(SELECT 1 FROM research_group_control_deliveries d
                WHERE d.control_id=c.id AND d.status='pending') ORDER BY c.seq LIMIT :limit""", {"limit": limit})]

    @staticmethod
    def _page(after, limit):
        if type(after) is not int or after < 0 or type(limit) is not int or not 1 <= limit <= 500:
            raise ValueError("Use a nonnegative seq cursor and page size from 1 to 500")

    def history(self, group_id, kind, *, after=0, limit=100):
        self._page(after, limit)
        self.store.require("research_groups", group_id)
        if kind not in {"messages", "controls"}:
            raise ValueError("Group history selects messages or controls")
        rows = self.store.all(f"""SELECT id,seq FROM research_group_{kind}
            WHERE group_id=:group AND seq>:after ORDER BY seq LIMIT :limit""", {"group": group_id, "after": after, "limit": limit + 1})
        read = self.message_receipt if kind == "messages" else self.control_receipt
        return {"items": [read(row["id"]) for row in rows[:limit]],
                "next_after": rows[limit - 1]["seq"] if len(rows) > limit else None}


def group_request(service, group_id, action, method, payload=None, command_id=None, query=None):
    """Dispatch groups/{id}/{messages,control,controls} after the parent's access check.

    POST callers wake each returned delivery.session_id. Worker ticks recover
    pending_controls() even after API process failure; reads never advance work.
    Query uses parse_qs lists, like the parent API. No service/API/worker edits here.
    """
    from .api import ApiError
    commands = GroupCommands(service)
    if method == "GET" and action in {"messages", "controls"}:
        query = query or {}
        return commands.history(group_id, action, after=int(query.get("after", ["0"])[0]),
                                limit=int(query.get("limit", ["100"])[0]))
    if method == "POST" and action in {"messages", "control"}:
        arguments = dict(payload or {})
        allowed = {"text", "targets", "recipient"} if action == "messages" else {"action", "targets", "instruction"}
        required = "text" if action == "messages" else "action"
        if required not in arguments or arguments.keys() - allowed:
            raise ValueError(f"Provide {required} and only supported Group fields")
        call = commands.message if action == "messages" else commands.control
        return call(group_id, command_id=command_id, **arguments)
    raise ApiError(405, "method_not_allowed", "Use GET/POST messages, GET controls, or POST control")
