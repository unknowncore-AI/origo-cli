"""Durable admission for the existing worker, without a scheduler or model loop."""
from __future__ import annotations

import json
from typing import Sequence

from aros_research.database import transaction
from aros_research.storage.sql import json_int
from aros_research.ttcs._runs import Conflict, digest, encode
from .sources import SourceCut, _new_cuts, _scope, _source_scopes, _validate_cut


UNSET = object()
MIND_TOPIC = "mind"
QUESTION = (
    "Integrate the newly saved research into the continuing user/project mind. "
    "Compare it with related understanding, correct mistakes, combine repeated insights "
    "and retain useful methods, lessons and open questions with their conditions. "
    "Improve existing topics where this makes the experience easier to reuse. "
    "Keep the resulting account concise and preserve project attribution."
)


class AutomaticDreaming:
    """Admission/state operations used by DreamingService in its own database."""

    def record_sources(self, scope: dict, source_cuts: Sequence[SourceCut]) -> int:
        """Record saved cuts under their actual owner, even before auto is enabled.

        Capture retries are harmless. User admission can read this user's project
        records; project admission never reads another project's records.
        """
        scope = _scope(scope)
        cuts = [_validate_cut(cut) for cut in source_cuts]
        for cut in cuts:
            _source_scopes(cut, scope)
            if any(_scope(ref.get("scope", scope)) != scope for ref in cut["refs"]):
                raise ValueError("register source cuts under their actual captured scope")
            for ref in cut["refs"]:
                ref["scope"] = scope
        added = 0
        # A user's cursor also reads project sources. Serialize just registration
        # in that stream so a smaller sequence cannot commit behind the cursor.
        source_owner = ("dreaming-source-stream", digest([scope["user_id"], scope["workspace_id"]]))
        with transaction(self.path, write=True, owner=source_owner) as db:
            for cut in cuts:
                key = digest([scope, cut["source_id"], cut["through_step"], cut["through_event"]])
                old = db.execute("SELECT cut FROM dreaming_sources WHERE source_key=:key", {"key": key}).fetchone()
                if old:
                    if old["cut"] != encode(cut):
                        raise Conflict("a saved source cut changed its immutable content")
                    continue
                db.execute("""INSERT INTO dreaming_sources(source_key,user_id,workspace_id,project_id,cut)
                    VALUES(:key,:user_id,:workspace_id,:project_id,:cut)""",
                           {**scope, "key": key, "project_id": scope.get("project_id"), "cut": encode(cut)})
                added += 1
        return added

    def automatic_config(self, scope: dict) -> dict:
        scope = _scope(scope)
        with transaction(self.path) as db:
            row = db.execute("SELECT * FROM dreaming_automatic WHERE scope_key=:scope_key", {"scope_key": digest(scope)}).fetchone()
        if row is None:
            return {"scope": scope, "enabled": False, "revision": 0, "config": {},
                    "source_cursor": 0, "last_job": None}
        return {"scope": scope, "enabled": bool(row["enabled"]), "revision": row["revision"],
                "config": json.loads(row["config"]), "source_cursor": row["source_cursor"], "last_job": row["last_job"]}

    def configure_auto(self, scope: dict, *, enabled: bool, expected_revision: int,
                       model=None, budget=None, budget_group_id=UNSET, workspace_root=None,
                       working_directory=None, tools=None, external_tools=None,
                       fallback_models=None, batch_size=None) -> dict:
        """Save explicit authorization; never create, replenish or transfer budgets.

        Disabling stops future admission. An admitted Run keeps its existing
        identity/control; pause or cancel it through the ordinary job control API.
        """
        scope = _scope(scope)
        if type(enabled) is not bool or type(expected_revision) is not int or expected_revision < 0:
            raise ValueError("enabled and an expected configuration revision are required")
        state = self.automatic_config(scope)
        if state["revision"] != expected_revision:
            raise Conflict("automatic Dreaming configuration changed")
        config = state["config"]
        updates = dict(model=model, budget=budget,
                       workspace_root=workspace_root, working_directory=working_directory,
                       tools=tools, external_tools=external_tools,
                       fallback_models=fallback_models, batch_size=batch_size)
        config.update({key: value for key, value in updates.items() if value is not None})
        if budget_group_id is not UNSET:
            if budget_group_id is None:
                config.pop("budget_group_id", None)
            else:
                config["budget_group_id"] = budget_group_id
        if enabled:
            if (not isinstance(config.get("model"), dict) or not config["model"].get("model")
                    or not isinstance(config.get("workspace_root"), str) or not config["workspace_root"].strip()):
                raise ValueError("automatic Dreaming requires an explicit model and workspace")
            limits = config.setdefault("budget", {})
            if (not isinstance(limits, dict) or set(limits) - {"max_turns", "max_total_tokens"}
                    or any(value is not None and (type(value) is not int or value <= 0) for value in limits.values())):
                raise ValueError("Run limits must be positive integers or explicitly unlimited")
            config.setdefault("tools", [])
            config.setdefault("external_tools", [])
            config.setdefault("fallback_models", [])
            config.setdefault("batch_size", 16)
            if "working_directory" in config and (not isinstance(config["working_directory"], str) or not config["working_directory"]):
                raise ValueError("working_directory must be a workspace-relative directory")
            if type(config["batch_size"]) is not int or not 1 <= config["batch_size"] <= 128:
                raise ValueError("batch_size must be between 1 and 128 saved cuts")
            names = {tool["name"] for tool in config["tools"]}
            if any(name not in names for name in config["external_tools"]):
                raise ValueError("external_tools must name declared tools")
            self._automatic_budget(scope, config)
        scope_key = digest(scope)
        with transaction(self.path, write=True, owner=("dreaming-policy", scope_key)) as db:
            current = db.execute("SELECT revision FROM dreaming_automatic WHERE scope_key=:scope_key",
                                 {"scope_key": scope_key}).fetchone()
            if (current["revision"] if current else 0) != expected_revision:
                raise Conflict("automatic Dreaming configuration changed")
            db.execute("""INSERT INTO dreaming_automatic(scope_key,scope,revision,enabled,config)
                VALUES(:scope_key,:scope,:revision,:enabled,:config) ON CONFLICT(scope_key) DO UPDATE SET
                revision=excluded.revision,enabled=excluded.enabled,config=excluded.config""",
                {"scope_key": scope_key, "scope": encode(scope), "revision": expected_revision + 1,
                 "enabled": int(enabled), "config": encode(config)})
        return self.automatic_config(scope)

    def _automatic_budget(self, scope, config):
        group_id = config.get("budget_group_id")
        if group_id is None:
            return None
        if not isinstance(group_id, str) or not group_id.strip():
            raise ValueError("budget_group_id must name an existing group when supplied")
        group = self.runs.gateway.budget_group(group_id)
        if group["scope"] != scope:
            raise ValueError("automatic Dreaming budget group must have the same scope")
        maximum = group.get("max_total_tokens")
        if maximum is not None and (type(maximum) is not int or maximum < 0):
            raise ValueError("automatic Dreaming budget group has an invalid token allowance")
        return group

    @staticmethod
    def _source_rows(db, scope, cursor, limit):
        clause = " AND project_id=:project_id" if scope.get("project_id") else ""
        return db.execute("""SELECT seq,cut FROM dreaming_sources
            WHERE user_id=:user_id AND workspace_id=:workspace_id AND seq>:cursor""" + clause + " ORDER BY seq LIMIT :limit",
            {**scope, "cursor": cursor, "limit": limit}).fetchall()

    def automatic_pending(self) -> list[dict]:
        """SQL-only worker discovery: no source-body reads or model calls."""
        pending = []
        with transaction(self.path) as db:
            revision = json_int(db.dialect, "j.request", "automatic", "revision")
            policies = db.execute(f"""SELECT a.* FROM dreaming_automatic a
                LEFT JOIN dreaming_topics t ON t.scope_key=a.scope_key AND t.topic=:topic
                LEFT JOIN dreaming_jobs j ON j.job_id=a.last_job
                WHERE a.enabled=1 AND t.active_job IS NULL AND
                (j.job_id IS NULL OR j.status IN ('published','no_changes') OR
                 (j.status IN ('failed','cancelled','conflict') AND
                  {revision} < a.revision))
                ORDER BY a.rowid""", {"topic": MIND_TOPIC}).fetchall()
            for row in policies:
                scope = json.loads(row["scope"])
                if self._source_rows(db, scope, row["source_cursor"], 1):
                    pending.append(scope)
        return pending

    def plan(self, scope: dict) -> dict:
        """Read a bounded admission plan without source bodies or gateway calls.

        A plan is observational, not a reservation. auto_tick rechecks the saved
        configuration/cursor when it reserves a Run. No Session scan is needed.
        """
        scope = _scope(scope)
        state = self.automatic_config(scope)
        result = {**state, "through_source": state["source_cursor"], "source_cuts": [],
                  "job_id": None, "status": "disabled"}
        if not state["enabled"]:
            return result
        if state["last_job"]:
            with transaction(self.path) as db:
                last = db.execute(f"""SELECT job_id,status,
                    {json_int(db.dialect, 'request', 'automatic', 'revision')} AS config_revision
                    FROM dreaming_jobs WHERE job_id=:job_id""", {"job_id": state["last_job"]}).fetchone()
            revision = last["config_revision"]
            if last["status"] not in {"published", "no_changes"}:
                if last["status"] not in {"failed", "cancelled", "conflict"} or revision == state["revision"]:
                    return {**result, "status": "active" if last["status"] in {"running", "ready", "publishing"} else "blocked",
                            "job_id": last["job_id"], "job_status": last["status"]}
        with transaction(self.path) as db:
            keys = {"scope_key": digest(scope), "topic": MIND_TOPIC}
            topic = db.execute("SELECT active_job FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic",
                               keys).fetchone()
            rows = self._source_rows(db, scope, state["source_cursor"], state["config"]["batch_size"])
            covered = {}
            if rows and topic and not topic["active_job"]:
                covered = json.loads(db.execute("SELECT covered FROM dreaming_topics WHERE scope_key=:scope_key AND topic=:topic",
                                               keys).fetchone()["covered"])
        if topic and topic["active_job"]:
            return {**result, "status": "active", "job_id": topic["active_job"]}
        cuts, through = {}, state["source_cursor"]
        for row in rows:
            cut = json.loads(row["cut"])
            if cut["source_id"] in cuts:
                break  # Preserve each saved version, including intermediate ones.
            previous = covered.get(cut["source_id"])
            if previous and previous["session_id"] == cut["session_id"] and all(
                    cut[key] <= previous[key] for key in ("through_step", "through_event")) and cut != previous:
                if all(cut[key] == previous[key] for key in ("through_step", "through_event")):
                    raise Conflict("a covered source version changed")
                through = row["seq"]
                continue
            if _new_cuts([cut], covered):
                cuts[cut["source_id"]] = cut
            through = row["seq"]
        result.update(source_cuts=list(cuts.values()), through_source=through,
                      status="ready" if cuts else "covered" if through != state["source_cursor"] else "up_to_date")
        if cuts:
            admission = {"revision": state["revision"], "after_source": state["source_cursor"], "through_source": through}
            result["job_id"] = "dreaming-auto-" + digest([scope, admission, list(cuts.values())])
        return result

    def auto_tick(self, scope: dict) -> dict | None:
        """Admit one saved plan, without a new runtime or polling model calls.

        Run recovery and publication use sync/publish/pending_ids unchanged.
        A failed/cancelled round needs an explicit configuration revision before
        a replacement is admitted. Waiting/paused Runs never get a replacement.
        """
        state = self.plan(scope)
        scope = state["scope"]
        if state["status"] in {"active", "blocked"}:
            return self.get(state["job_id"])
        if state["status"] != "ready":
            if state["status"] == "covered":
                with transaction(self.path, write=True, owner=("dreaming-policy", digest(scope))) as db:
                    db.execute("""UPDATE dreaming_automatic SET source_cursor=
                        CASE WHEN source_cursor<:through THEN :through ELSE source_cursor END
                        WHERE scope_key=:scope_key AND revision=:revision""",
                        {"through": state["through_source"], "scope_key": digest(scope), "revision": state["revision"]})
            return None
        self._automatic_budget(scope, state["config"])
        admission = {"revision": state["revision"], "after_source": state["source_cursor"],
                     "through_source": state["through_source"]}
        config = {key: value for key, value in state["config"].items() if key != "batch_size"}
        return self.submit(state["job_id"], scope=scope, topic=MIND_TOPIC, question=QUESTION,
                           source_cuts=[SourceCut(**cut) for cut in state["source_cuts"]],
                           _automatic=admission, **config)

    def advance_automatic(self, scope: dict) -> dict | None:
        return self.auto_tick(scope)

    def mind(self, scope: dict) -> dict:
        """Persistent continuing understanding, separate from injected summaries."""
        scope = _scope(scope)
        try:
            memory = self.memory(scope, MIND_TOPIC)
        except KeyError:
            memory = {"text": "", "revision": 0, "covered": {}}
        publication = self._current("dreaming-" + digest([scope, MIND_TOPIC]), scope)
        return {"scope": scope, **memory, "published": publication,
                "automatic": self.automatic_config(scope)}
