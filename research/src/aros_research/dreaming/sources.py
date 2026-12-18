"""Immutable research cuts and their user/project attribution."""
from __future__ import annotations

import json
from dataclasses import asdict, dataclass
from typing import Mapping, Sequence

from aros_research.ttcs._runs import Conflict, encode


@dataclass(frozen=True)
class SourceCut:
    source_id: str
    session_id: str
    through_step: int
    through_event: int
    refs: Sequence[Mapping[str, object]]


def _scope(scope: Mapping) -> dict:
    allowed = {"user_id", "workspace_id", "project_id"}
    if set(scope) - allowed or any(not isinstance(scope.get(key), str) or not scope[key].strip()
                                  for key in ("user_id", "workspace_id")):
        raise ValueError("scope needs user_id/workspace_id and optional project_id")
    if "project_id" in scope and (not isinstance(scope["project_id"], str) or not scope["project_id"].strip()):
        raise ValueError("project_id must be nonempty when present")
    return dict(scope)


def _validate_cut(cut: SourceCut) -> dict:
    if any(not isinstance(value, str) or not value.strip() for value in (cut.source_id, cut.session_id)):
        raise ValueError("SourceCut requires stable source_id and session_id")
    if any(type(value) is not int or value < 0 for value in (cut.through_step, cut.through_event)):
        raise ValueError("SourceCut cursors must be nonnegative integers")
    if not cut.through_step and not cut.through_event:
        raise ValueError("SourceCut must identify committed Step/event material")
    if not cut.refs or any(not ref.get("object_id") or not ref.get("version_id") for ref in cut.refs):
        raise ValueError("SourceCut requires explicit object/version references")
    return json.loads(encode(asdict(cut)))


def _source_scopes(cut: dict, target: dict) -> None:
    for ref in cut["refs"]:
        owner = _scope(ref.get("scope", target))
        if any(owner[key] != target[key] for key in ("user_id", "workspace_id")):
            raise ValueError("source belongs to another user or workspace")
        if target.get("project_id") and owner.get("project_id") not in (None, target["project_id"]):
            raise ValueError("source belongs to another project")


def _new_cuts(cuts: list[dict], covered: dict) -> list[dict]:
    novel = []
    for cut in cuts:
        previous = covered.get(cut["source_id"])
        if previous:
            if previous["session_id"] != cut["session_id"]:
                raise Conflict("source_id changed its Session attribution")
            cursors = ("through_step", "through_event")
            if any(cut[key] < previous[key] for key in cursors):
                raise Conflict("SourceCut goes behind the covered cursor")
            if all(cut[key] == previous[key] for key in cursors):
                if cut != previous:
                    raise Conflict("the same committed source cut changed its references")
                continue
        novel.append(cut)
    return novel
