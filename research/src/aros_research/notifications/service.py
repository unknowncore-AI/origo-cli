"""A bounded projection of human-visible Research events and its delivery owner."""
from datetime import datetime, timedelta, timezone
from hashlib import sha256
import json
import uuid

from ..core.store import encode
from ..database import migrate
from ..storage.sql import json_text
from ..ttcs import Conflict
from .config import validate

MAX_ATTEMPTS = 5
LEASE_SECONDS = 60


def stable_id(prefix, *parts):
    return prefix + "_" + sha256(encode(parts).encode()).hexdigest()[:40]


def for_application(app, service):
    return Notifications(service, app.user_id or getattr(app, "personal_user_id", None),
                         personal=not app.user_id, gateway=app.gateway)


class Notifications:
    def __init__(self, service, user_id, *, personal=False, clock=None, gateway=None):
        if not isinstance(user_id, str) or not user_id.strip():
            raise ValueError("Notifications require the authenticated account identity")
        self.service, self.store, self.db = service, service.store, service.db
        self.user_id = user_id
        self.personal = personal
        self.gateway = gateway
        self.clock = clock or (lambda: datetime.now(timezone.utc))
        migrate(self.db, "research_0004")

    def _now(self):
        return self.clock().isoformat()

    def _transaction(self, session_id=None):
        return self.store.transaction(session_id, owner=("notifications", self.user_id))

    def pending_sessions(self, limit=16):
        scope_filter = "1=1" if self.personal else json_text(self.db.dialect, "s.scope", "user_id") + "=:user"
        return [row["id"] for row in self.store.all(f"""SELECT s.id FROM research_sessions s
            LEFT JOIN research_notification_cursors c ON c.session_id=s.id AND c.recipient_user_id=:user
            WHERE {scope_filter} AND EXISTS(
                SELECT 1 FROM research_events e WHERE e.session_id=s.id AND e.seq>COALESCE(c.event_seq,0))
            ORDER BY COALESCE(c.event_seq,(SELECT e.seq-1 FROM research_events e
                WHERE e.session_id=s.id ORDER BY e.seq LIMIT 1)),s.created_at,s.id LIMIT :limit""",
            {"user": self.user_id, "limit": limit})]

    def project(self, limit=100, *, session_id=None):
        if type(limit) is not int or not 1 <= limit <= 1000:
            raise ValueError("Projection limit must be between 1 and 1000")
        processed = 0
        sessions = [session_id] if session_id else self.pending_sessions()
        for ident in sessions:
            # Session writers allocate event seq inside this same owner lock.
            # A global max(seq) cursor could skip an earlier uncommitted event
            # from another Session; each Session therefore has its own cursor.
            with self._transaction(ident):
                session = self.store.require("research_sessions", ident)
                scope = json.loads(session["scope"])
                if not self.personal and scope.get("user_id") != self.user_id:
                    raise KeyError("Session does not belong to this notification account")
                row = self.store.one("""SELECT event_seq FROM research_notification_cursors
                    WHERE recipient_user_id=:user AND session_id=:session""", {"user": self.user_id, "session": ident})
                events = self.store.all("""SELECT * FROM research_events WHERE session_id=:session
                    AND seq>:after ORDER BY seq LIMIT :limit""",
                    {"session": ident, "after": row["event_seq"] if row else 0, "limit": limit - processed})
                for event in events:
                    self._event(session, scope, event)
                if events:
                    self.db.execute("""INSERT INTO research_notification_cursors(recipient_user_id,session_id,event_seq)
                        VALUES(:user,:session,:seq) ON CONFLICT(recipient_user_id,session_id)
                        DO UPDATE SET event_seq=excluded.event_seq""",
                        {"user": self.user_id, "session": ident, "seq": events[-1]["seq"]})
                processed += len(events)
            if processed == limit:
                break
        return processed

    def _event(self, session, scope, event):
        data = json.loads(event["data"])
        message_id = decision_id = resolved = None
        if event["kind"] in {"decision_resolved", "decision_withdrawn"}:
            self.db.execute("""UPDATE research_notifications SET resolved_at=:time
                WHERE recipient_user_id=:user AND decision_id=:decision""",
                {"time": event["created_at"], "user": self.user_id, "decision": data["decision_id"]})
            return
        if event["kind"] in ("decision_requested", "inquiry_required"):
            if data.get("inquiry"):
                return
            record = self.store.require("research_decisions", data["decision_id"])
            kind, decision_id, source_id = "decision_requested", record["id"], record["id"]
            text, actor = record["question"], data.get("actor", record["actor"])
            resolved = record["resolved_at"]
            title = f"{actor} needs your decision"
        elif event["kind"] == "message":
            record = self.store.require("research_messages", data["message_id"])
            if record["actor"] == "human" or record["recipient"] not in (None, "human") or record["kind"] not in {"communication", "response"}:
                return
            kind = "reply" if record["kind"] == "response" else "communication"
            message_id = source_id = record["id"]
            text = "\n".join(block.get("text", "") for block in json.loads(record["content"]) if block.get("type") == "text")
            actor = record["actor"]
            title = f"{actor} replied" if kind == "reply" else f"Message from {actor}"
        else:
            return
        if record["session_id"] != session["id"]:
            raise ValueError("Notification source belongs to another Session")
        ident = stable_id("notification", self.user_id, kind, source_id)
        self.db.execute("""INSERT INTO research_notifications
            (id,recipient_user_id,scope,session_id,kind,source_id,source_event_seq,message_id,decision_id,
             actor,title,preview,created_at,resolved_at)
            VALUES(:id,:user,:scope,:session,:kind,:source,:seq,:message,:decision,:actor,:title,:preview,:created,:resolved)
            ON CONFLICT(recipient_user_id,kind,source_id) DO NOTHING""",
            {"id": ident, "user": self.user_id, "scope": encode(scope), "session": session["id"], "kind": kind,
             "source": source_id, "seq": event["seq"], "message": message_id, "decision": decision_id,
             "actor": actor, "title": title, "preview": text[:1200], "created": event["created_at"], "resolved": resolved})
        if not resolved:
            for channel in self._channel_rows():
                settings = json.loads(channel["settings"])
                # Enabling external delivery does not send an old history dump.
                if settings["enabled"] and event["created_at"] >= channel["created_at"] and kind in settings["events"]:
                    actual_scope = {**scope, "session_id": session["id"]}
                    if all(actual_scope.get(key) == value for key, value in settings["scope_filter"].items()):
                        self._enqueue(ident, channel)

    @staticmethod
    def _notice(row):
        result = dict(row)
        result.pop("source_id", None)
        result["scope"] = json.loads(result["scope"])
        return {key: value for key, value in result.items() if value is not None}

    def get(self, ident):
        row = self.store.one("SELECT * FROM research_notifications WHERE id=:id AND recipient_user_id=:user",
                             {"id": ident, "user": self.user_id})
        if not row:
            raise KeyError("No such notification")
        return self._notice(row)

    def list(self, *, before=None, limit=50, unread=False):
        if type(limit) is not int or not 1 <= limit <= 200 or (before is not None and (type(before) is not int or before < 1)):
            raise ValueError("Invalid notification cursor or limit")
        query = "SELECT * FROM research_notifications WHERE recipient_user_id=:user"
        params = {"user": self.user_id, "limit": limit + 1}
        if before is not None:
            query += " AND seq<:before"
            params["before"] = before
        if unread:
            query += " AND read_at IS NULL"
        rows = self.store.all(query + " ORDER BY seq DESC LIMIT :limit", params)
        count = self.db.execute("SELECT COUNT(*) FROM research_notifications WHERE recipient_user_id=:user AND read_at IS NULL",
                                {"user": self.user_id}).fetchone()[0]
        result = {"items": [self._notice(row) for row in rows[:limit]], "unread_count": count}
        if len(rows) > limit:
            result["next_before"] = rows[limit - 1]["seq"]
        return result

    def mark_read(self, ident):
        with self._transaction():
            self.get(ident)
            self.db.execute("""UPDATE research_notifications SET read_at=COALESCE(read_at,:time)
                WHERE id=:id AND recipient_user_id=:user""", {"id": ident, "time": self._now(), "user": self.user_id})
            return self.get(ident)

    def _channel_rows(self):
        return self.store.all("SELECT * FROM research_notification_channels WHERE recipient_user_id=:user ORDER BY id",
                              {"user": self.user_id})

    @staticmethod
    def _channel(row):
        return {**json.loads(row["settings"]), "id": row["id"], "revision": row["revision"], "updated_at": row["updated_at"]}

    def channels(self):
        return [self._channel(row) for row in self._channel_rows()]

    def save_channel(self, ident, *, expected_revision, **settings):
        if not isinstance(ident, str) or not ident.strip() or len(ident) > 120 or any(c in ident for c in "/\\\x00"):
            raise ValueError("Channel id must be a single path segment")
        if type(expected_revision) is not int or expected_revision < 0:
            raise ValueError("expected_revision must be nonnegative")
        settings = validate(settings)
        with self._transaction():
            row = self.store.one("SELECT * FROM research_notification_channels WHERE recipient_user_id=:user AND id=:id",
                                  {"user": self.user_id, "id": ident})
            revision = row["revision"] if row else 0
            # An identical retry after a lost PUT response returns its receipt.
            if row and revision == expected_revision + 1 and json.loads(row["settings"]) == settings:
                return self._channel(row)
            if revision != expected_revision:
                raise Conflict("Notification channel revision changed")
            if row is None and len(self._channel_rows()) >= 16:
                raise ValueError("At most 16 notification channels may be configured per account")
            at = self._now()
            self.db.execute("""INSERT INTO research_notification_channels(recipient_user_id,id,settings,revision,created_at,updated_at)
                VALUES(:user,:id,:settings,:revision,:created,:updated)
                ON CONFLICT(recipient_user_id,id) DO UPDATE SET settings=excluded.settings,
                revision=excluded.revision,updated_at=excluded.updated_at""",
                {"user": self.user_id, "id": ident, "settings": encode(settings), "revision": revision + 1,
                 "created": at, "updated": at})
            return {**settings, "id": ident, "revision": revision + 1, "updated_at": at}

    def _enqueue(self, notification_id, channel):
        ident = stable_id("delivery", notification_id, channel["id"])
        self.db.execute("""INSERT INTO research_notification_deliveries
            (id,notification_id,recipient_user_id,channel_id,channel_revision,channel_settings,state,attempts,attempt_limit,next_attempt_at)
            VALUES(:id,:notification,:user,:channel,:revision,:settings,'pending',0,:attempt_limit,:time)
            ON CONFLICT(notification_id,channel_id) DO NOTHING""",
            {"id": ident, "notification": notification_id, "user": self.user_id, "channel": channel["id"],
             "revision": channel["revision"], "settings": channel["settings"], "attempt_limit": MAX_ATTEMPTS, "time": self._now()})

    @staticmethod
    def _delivery(row):
        fields = ("id", "notification_id", "channel_id", "channel_revision", "state", "attempts", "next_attempt_at",
                  "started_at", "delivered_at", "last_error")
        result = {key: row[key] for key in fields}
        result["last_error"] = json.loads(result["last_error"]) if result["last_error"] else None
        return {key: value for key, value in result.items() if value is not None}

    def _delivery_row(self, ident):
        row = self.store.one("SELECT * FROM research_notification_deliveries WHERE id=:id AND recipient_user_id=:user",
                             {"id": ident, "user": self.user_id})
        if row is None:
            raise KeyError("No such notification delivery")
        return row

    def deliveries(self, notification_id):
        self.get(notification_id)
        return [self._delivery(row) for row in self.store.all("""SELECT * FROM research_notification_deliveries
            WHERE notification_id=:notice AND recipient_user_id=:user ORDER BY channel_id""",
            {"notice": notification_id, "user": self.user_id})]

    def pending_ids(self, limit=50):
        return [row["id"] for row in self.store.all("""SELECT id FROM research_notification_deliveries
            WHERE recipient_user_id=:user AND ((state='pending' AND next_attempt_at<=:time)
            OR (state='sending' AND lease_until<=:time)) ORDER BY next_attempt_at,id LIMIT :limit""",
            {"user": self.user_id, "time": self._now(), "limit": limit})]

    def retry(self, ident, *, allow_uncertain=False):
        with self._transaction():
            row = self._delivery_row(ident)
            if row["state"] in {"delivered", "pending"}:
                return self._delivery(row)
            if row["state"] == "sending":
                raise Conflict("This delivery is still in progress")
            if row["state"] == "uncertain" and not allow_uncertain:
                raise Conflict("Delivery may already have arrived; explicit allow_uncertain is required to resend")
            channel = self.store.one("SELECT * FROM research_notification_channels WHERE recipient_user_id=:user AND id=:id",
                                     {"user": self.user_id, "id": row["channel_id"]})
            if not channel or not json.loads(channel["settings"])["enabled"]:
                raise ValueError("Enable the channel before retrying delivery")
            self.db.execute("""UPDATE research_notification_deliveries SET state='pending',attempt_limit=attempts+:attempts,
                next_attempt_at=:time,last_error=NULL,claim=NULL,lease_until=NULL,channel_settings=:settings,
                channel_revision=:revision WHERE id=:id""",
                {"id": ident, "time": self._now(), "settings": channel["settings"], "revision": channel["revision"], "attempts": MAX_ATTEMPTS})
            return self._delivery(self._delivery_row(ident))

    def deliver_one(self, ident, *, resolver=None):
        from .transport import DeliveryFailure, send
        with self._transaction():
            row = self._delivery_row(ident)
            if row["state"] == "sending" and row["lease_until"] <= self._now():
                self._finish(ident, "uncertain", {"code": "worker_interrupted", "message":
                    "The worker stopped before recording a delivery acknowledgement; review before resending"})
                return self._delivery(self._delivery_row(ident))
            if row["state"] != "pending" or row["next_attempt_at"] > self._now():
                return self._delivery(row)
            channel = self.store.one("SELECT settings FROM research_notification_channels WHERE recipient_user_id=:user AND id=:id",
                                     {"user": self.user_id, "id": row["channel_id"]})
            notice = self.get(row["notification_id"])
            if not channel or not json.loads(channel["settings"])["enabled"]:
                self._finish(ident, "failed", {"code": "channel_disabled", "message": "Notification channel is disabled"})
                return self._delivery(self._delivery_row(ident))
            if notice.get("decision_id"):
                from ..core.decisions import read
                decision = read(self.service, notice["decision_id"])
                if "active_number" in decision:
                    notice["active_number"] = decision["active_number"]
                if decision["status"] != "pending":
                    message = "This question was withdrawn" if decision["status"] == "withdrawn" else "This decision has already been answered"
                    self._finish(ident, "failed", {"code": "decision_" + decision["status"], "message": message})
                    return self._delivery(self._delivery_row(ident))
            claim = uuid.uuid4().hex
            at = self.clock()
            self.db.execute("""UPDATE research_notification_deliveries SET state='sending',attempts=attempts+1,
                started_at=:time,claim=:claim,lease_until=:lease WHERE id=:id""",
                {"id": ident, "time": at.isoformat(), "claim": claim, "lease": (at + timedelta(seconds=LEASE_SECONDS)).isoformat()})
            settings = json.loads(row["channel_settings"])
        # No Session/account/SQL owner lock is held while talking to a network.
        try:
            send(settings, notice, ident, resolver=resolver, gateway=self.gateway)
            failure = None
        except DeliveryFailure as error:
            failure = error
        with self._transaction():
            current = self._delivery_row(ident)
            if current["state"] != "sending" or current["claim"] != claim:
                return self._delivery(current)
            if failure is None:
                self._finish(ident, "delivered")
            elif failure.uncertain:
                self._finish(ident, "uncertain", failure.detail)
            elif failure.retryable and current["attempts"] < current["attempt_limit"]:
                delay = 2 ** (MAX_ATTEMPTS - (current["attempt_limit"] - current["attempts"]))
                self._finish(ident, "pending", failure.detail,
                    next_attempt=(self.clock() + timedelta(seconds=delay)).isoformat())
            else:
                self._finish(ident, "failed", failure.detail)
            return self._delivery(self._delivery_row(ident))

    def _finish(self, ident, state, error=None, next_attempt=None):
        self.db.execute("""UPDATE research_notification_deliveries SET state=:state,last_error=:error,
            next_attempt_at=:next,delivered_at=:delivered,claim=NULL,lease_until=NULL WHERE id=:id""",
            {"id": ident, "state": state, "error": encode(error) if error else None, "next": next_attempt,
             "delivered": self._now() if state == "delivered" else None})
