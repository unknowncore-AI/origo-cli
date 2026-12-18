"""Explicit, stopped-Run repair of trusted system observation envelopes."""
from __future__ import annotations

import argparse
from contextlib import closing, contextmanager
from copy import deepcopy
import json
from pathlib import Path
import sqlite3
import sys

from aros_research.database import StorageConfig, connect
from aros_research.storage.sqlite import connect_sqlite
from aros_research.core.store import encode
from .observations import project

SUFFIX = ":observations-v1"
STOPPED = {"waiting", "paused"}
TERMINAL = {"completed", "failed", "cancelled"}


@contextmanager
def _read(target):
    if target.storage.kind == "sqlite":
        with closing(connect_sqlite(target.local_path, readonly=True)) as db:
            db.row_factory = sqlite3.Row
            yield db
    else:
        with closing(connect(target)) as db, db.transaction():
            db.execute("SET TRANSACTION READ ONLY")
            yield db


def _records(target, snapshot, command_id):
    run_id = snapshot["spec"]["run_id"]
    with _read(target) as db:
        run = db.execute("SELECT session_id,spec FROM research_runs WHERE id=:run", {"run": run_id}).fetchone()
        if run is None or run["session_id"] != snapshot["spec"]["domain"].get("session_id"):
            raise ValueError("Run has no matching research owner")
        if json.loads(run["spec"])["scope"] != snapshot["spec"]["scope"]:
            raise ValueError("Run scope differs from its recorded research owner")
        session = {"session": run["session_id"]}
        authors = {row["id"]: row["actor"] for row in db.execute(
            "SELECT id,actor FROM research_messages WHERE session_id=:session", session)}
        delivered = [dict(row) for row in db.execute("""SELECT run_id,command_id,payload FROM research_outbox
            WHERE session_id=:session AND operation='input'""", session)]
        jobs = [dict(row) for row in db.execute("""SELECT * FROM research_context_requests WHERE run_id=:run
            AND (state IN ('pending','organizing','resume_pending') OR (state='superseded' AND error=:reason))""",
            {"run": run_id, "reason": _reason(command_id)})]
    return delivered, authors, jobs


def project_inputs(messages, delivered, authors):
    """Authenticate the producer's wire identity and exact delivered content."""
    trusted = {}
    for row in delivered:
        wire = json.loads(row["payload"])
        if wire.get("role") != "user":
            continue
        ident = wire["message_id"]
        if row["command_id"].startswith("branch-result:"):
            author = authors.get(ident)
            kind = "branch"
        else:
            suffix = ":" + row["run_id"]
            if not ident.endswith(suffix):
                continue
            delivery_id = ident[:-len(suffix)]
            if row["command_id"] != f"input:{row['run_id']}:{delivery_id}":
                continue
            author = authors.get(delivery_id.split(":result:", 1)[0])
            kind = "observed"
        if author and author != "human":
            trusted.setdefault(ident, []).append((wire, kind, row["command_id"]))
    selected, changed, envelopes = deepcopy(messages), 0, 0
    for message in selected:
        if message.get("role") != "user":
            continue
        matches = [item for item in trusted.get(message["message_id"], [])
                   if item[0]["content"] == message.get("content")]
        if not matches:
            continue
        _, kind, command = matches[0]
        # Both producers append their envelope last. Earlier authored text is
        # not a system envelope even if it quotes the same prefix.
        blocks = message["content"]
        block = blocks[-1] if blocks else {}
        if block.get("type") != "text":
            continue
        heading, separator, body = block["text"].partition("\n")
        if not separator or not (heading.startswith("Dialogue branch returned.") if kind == "branch"
                                  else heading.startswith("Observed result from Run ")):
            continue
        observations = json.loads(body)
        if not isinstance(observations, dict):
            raise ValueError("Trusted observation envelope is not an object")
        if kind == "branch" and command != "branch-result:" + observations.get("branch_id", ""):
            raise ValueError("Branch receipt does not match its observation source")
        if kind == "observed" and not heading.startswith("Observed result from Run " + observations.get("run_id", "") + ". "):
            raise ValueError("Observation heading does not match its source Run")
        projected = project(observations)
        if projected == observations:
            continue
        block["text"] = heading + "\n" + encode(projected)
        message["message_id"] += SUFFIX
        changed += 1
        envelopes += 1
    if len({item["message_id"] for item in selected}) != len(selected):
        raise ValueError("Repair message identity collides with existing context")
    return selected, {"messages": len(messages), "trusted_inputs": len(trusted),
        "changed_messages": changed, "projected_envelopes": envelopes,
        "before_characters": len(encode(messages)), "after_characters": len(encode(selected))}


def source_ref(snapshot, command_id):
    try:
        previous = json.loads(snapshot.get("context_source_ref") or "null")
    except (TypeError, ValueError):
        previous = None
    if not isinstance(previous, dict) or previous.get("schema") != "research-context-source.v1" or not previous.get("ref"):
        previous = {"schema": "research-observations-repair.v1", "run_id": snapshot["spec"]["run_id"]}
    return encode({**previous, "observation_repair": {
        "command_id": command_id, "context_version": snapshot.get("context_version", 0) + 1}})


def _reason(command_id):
    return "Observation envelope repair: " + command_id


def _retire(data_dir, storage, gateway, target, jobs, command_id):
    from aros_research.continuation import ContinuationService
    from aros_research.context_recovery import ContextRecovery
    from aros_research.core import ResearchService

    continuation_target = storage.target(data_dir / "continuation.sqlite", "continuation")
    continuation = (ContinuationService(continuation_target, gateway, None)
                    if storage.kind != "sqlite" or continuation_target.local_path.is_file() else None)
    with closing(connect(target)) as db:
        service = ResearchService(db, gateway)
        recovery = ContextRecovery(None, service)
        for row in jobs:
            # Stop future owner dispatch before cancelling/retiring its source cut.
            # The marker also makes an interrupted cancellation retryable.
            recovery._save(row, "superseded", error=_reason(command_id))
            if continuation is None:
                continue
            try:
                continuation.get(row["id"])
            except KeyError:
                continue
            spec = continuation.organizer_spec(row["id"])
            if spec is not None:
                try:
                    organizer = gateway.get(spec["run_id"])
                except Exception as error:
                    if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                        raise
                else:
                    if organizer["status"] not in TERMINAL:
                        organizer = gateway.control(spec["run_id"], "cancel", command_id + ":cancel:" + row["id"])
                    if organizer["status"] not in TERMINAL:
                        raise ValueError("Organizer cancellation is pending; retry repair after it settles")
            job = continuation.retire(row["id"], _reason(command_id))
            recovery._save(row, "superseded", job=job, error=_reason(command_id))


def repair(data_dir, gateway, run_id, command_id, *, apply=False, storage=None):
    if not command_id.strip():
        raise ValueError("command_id must not be empty")
    data_dir, storage = Path(data_dir), storage or StorageConfig.from_environment()
    target = storage.target(data_dir / "research.sqlite", "research")
    snapshot = gateway.get(run_id)
    if snapshot["status"] not in STOPPED:
        raise ValueError("Observation repair requires a waiting or paused Run")
    delivered, authors, jobs = _records(target, snapshot, command_id)
    messages, report = project_inputs(snapshot["messages"], delivered, authors)
    report.update(context_requests=len(jobs), retired_requests=0, applied=0)
    if not apply or not report["changed_messages"]:
        return report
    if jobs:
        _retire(data_dir, storage, gateway, target, jobs, command_id)
        report["retired_requests"] = len(jobs)
    current = gateway.get(run_id)
    if (current["status"] not in STOPPED or current["messages"] != snapshot["messages"]
            or current.get("context_version", 0) != snapshot.get("context_version", 0)):
        raise ValueError("Parent context or control changed; inspect and retry repair")
    updated = gateway.update_context(run_id, messages, source_ref(current, command_id), command_id,
                                     expected_revision=current["revision"])
    from aros_research.core import ResearchService
    from aros_research.core.dispatch import observe
    with closing(connect(target)) as db:
        observe(ResearchService(db, gateway), updated)
    report["applied"] = 1
    return report


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--data-dir", required=True, type=Path)
    parser.add_argument("--harness", required=True)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--command-id", required=True)
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args(argv)
    from aros_research.client import HttpHarnessClient
    try:
        report = repair(args.data_dir, HttpHarnessClient(args.harness), args.run_id, args.command_id, apply=args.apply)
    except Exception as error:
        # Provider/native exception bodies can contain full requests or credentials.
        print(encode({"errors": 1, "error_type": type(error).__name__}), file=sys.stderr)
        return 1
    print(encode(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
