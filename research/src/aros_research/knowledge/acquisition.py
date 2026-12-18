"""One durable material-acquisition request with independent source pipelines."""
from __future__ import annotations

import base64
from concurrent.futures import FIRST_COMPLETED, ThreadPoolExecutor, wait
from contextlib import contextmanager
from contextvars import copy_context
from dataclasses import asdict, replace
from datetime import datetime, timezone
from functools import partial
import hashlib
import json
import mimetypes
import os
from pathlib import Path
import re
import stat
import subprocess
from urllib.error import URLError

import yaml

from ..client import HarnessError
from ..maintenance import check_interruption, interruption_requested
from ..database import connect, local_path, migrate, transaction
from ..storage.heads import HEADS
from ..storage.locks import OperationBusy
from ..storage.sql import json_array_length, json_text
from ._storage import atomic_json, encoded, identity, normalize_scope as _scope, operation_lock, scope_filter
from .client import UniverseConflict, UniverseError, UniverseNotFound
from .download import AcquisitionLimits, DownloadError, RETRYABLE_TRANSFER_CODES, RETRYABLE_TRANSFER_ERRORS, copy_stream, fetch_url, normalize_url
from .ocr import OCRConfig
from . import parsing, wikimedia


_ACQUISITION_CONTROLS = """EXISTS(SELECT 1 FROM auxiliary_commands c
    WHERE c.owner='knowledge-acquisition:' || knowledge_acquisitions.key
    AND c.operation='work_control' AND c.delivered=0)"""
_ACQUISITION_WORK = "control_state='active' AND (result_json IS NULL OR interpretation_ready=0)"
_PENDING_ACQUISITIONS = f"(({_ACQUISITION_WORK}) OR {_ACQUISITION_CONTROLS})"


def _source(source):
    if isinstance(source, str):
        source = {"url": source} if source.startswith(("http://", "https://")) else {"path": source}
    source = dict(source)
    if set(source) - {"url", "path", "ref", "parse", "parse_cursor", "media_type", "ocr", "title", "material_type"}:
        raise ValueError("Source accepts url/path/ref, parse, parse_cursor, media_type, ocr, title and material_type")
    if sum(key in source for key in ("url", "path", "ref")) != 1:
        raise ValueError("Each source needs exactly one of url, path or ref")
    if "url" in source:
        source["url"] = normalize_url(source["url"])
    elif "path" in source:
        source["path"] = str(Path(source["path"]).absolute())
    elif set(source["ref"]) != {"origin", "object_id", "version_id"}:
        raise ValueError("Source ref must identify an exact Universe version")
    if not isinstance(source.get("parse", True), bool):
        raise ValueError("parse must be boolean")
    if source.get("ocr", "off") not in {"off", "auto", "force"}:
        raise ValueError("ocr must be off, auto or force")
    for field in ("title", "material_type"):
        if field in source:
            if not isinstance(source[field], str) or not source[field].strip():
                raise ValueError(field + " must be a nonempty string")
            source[field] = source[field].strip()
    source.setdefault("parse", True)
    if "parse_cursor" in source:
        if "ref" not in source or not source["parse"]:
            raise ValueError("Parsing continuation requires an exact retained ref and parse=True")
        source["parse_cursor"] = parsing.validate_cursor(source["parse_cursor"])
    return source


def _provenance(source):
    if "path" in source:
        return {"kind": "file", "name": Path(source["path"]).name}
    return {key: source[key] for key in ("url", "ref") if key in source}


def _status(total, finished, ready, retained, *, files_pending, control_state="active"):
    if control_state != "active":
        return control_state
    if finished != total or files_pending:
        return "pending"
    return "completed" if ready == total else "partial" if retained else "failed"


_MARKDOWN_NAMES = (".md", ".markdown", ".mdown", ".mkd")
_HEADING = re.compile(r"^ {0,3}#[ \t]+(.+?)[ \t]*$")
_FENCE = re.compile(r"^ {0,3}(`{3,}|~{3,})(.*)$")


def document_title(path, fetched):
    name = str(fetched.get("filename") or "").lower()
    if not (name.endswith(_MARKDOWN_NAMES) or str(fetched.get("media_type") or "").startswith("text/markdown")):
        return None
    try:
        with open(path, "rb") as file:
            lines = file.read(16384).decode("utf-8", errors="ignore").lstrip("\ufeff").splitlines()[:80]
    except OSError:
        return None
    title, start = None, 0
    if lines and lines[0].strip() == "---":
        for index, line in enumerate(lines[1:], 1):
            if line.strip() in {"---", "..."}:
                start = index + 1
                try:
                    metadata = yaml.safe_load("\n".join(lines[1:index]))
                except yaml.YAMLError:
                    metadata = None
                if isinstance(metadata, dict) and isinstance(metadata.get("title"), str):
                    title = metadata["title"].strip()
                break
    if not title:
        fence = ""
        for line in lines[start:]:
            marker = _FENCE.match(line)
            if fence:
                if marker and marker[1][0] == fence[0] and len(marker[1]) >= len(fence) and not marker[2].strip():
                    fence = ""
                continue
            if marker:
                fence = marker[1]
                continue
            match = _HEADING.match(line)
            if match:
                title = re.sub(r"[ \t]+#+[ \t]*$", "", match[1])
                break
    title = " ".join((title or "").split())
    return title if 0 < len(title) <= 200 else None


class AcquisitionService:
    def __init__(self, universe, state_path, limits=None, ocr_config=None, *, workspace_root=None, gateway=None,
                 blocking_locks=True):
        self.universe = universe
        self.exact_scope = getattr(universe, "exact_scope", False)
        self.state_path = state_path
        path = local_path(state_path).absolute()
        self.root = path.with_name(path.name + ".acquisition")
        self.root.mkdir(parents=True, exist_ok=True)
        self.limits = limits or AcquisitionLimits()
        self.ocr_config = ocr_config
        self.gateway = gateway
        self.blocking_locks = blocking_locks
        self.workspace_root = str(Path(workspace_root).resolve()) if workspace_root is not None else None
        db = connect(state_path)
        try:
            migrate(db, HEADS["knowledge"])
        finally:
            db.close()

    @contextmanager
    def _db(self, *, write=False, owner=None):
        with transaction(self.state_path, write=write, owner=owner) as db:
            yield db

    def _lock(self, kind, key):
        return operation_lock(self.state_path, self.root / "locks" / f"{kind}-{key}.lock", kind, key,
                              blocking=self.blocking_locks)

    def _control_state(self, key):
        with self._db() as db:
            return db.execute("SELECT control_state FROM knowledge_acquisitions WHERE key=:key",
                              {"key": key}).fetchone()[0]

    def prepare(self, sources, *, scope, operation_id, interpretation_spec=None, interpretation_required=False,
                result_limit=None):
        scope = _scope(scope)
        if result_limit is not None and (type(result_limit) is not int or not 1 <= result_limit <= 200):
            raise ValueError("limit must be 1..200")
        sources = [_source(source) for source in sources]
        if not sources or not operation_id:
            raise ValueError("Provide sources and operation_id")
        if interpretation_spec is not None:
            from ._storage import visible_scope
            if not visible_scope(scope, interpretation_spec["scope"]) or not interpretation_spec.get("budget_group_id"):
                raise ValueError("Material interpretation requires a caller that can read the material and its shared allowance")
        request = {"sources": sources, "limits": asdict(self.limits)}
        if self.ocr_config is not None or any(source.get("ocr", "off") != "off" for source in sources):
            request["ocr_config"] = asdict(self.ocr_config or OCRConfig())
        key = identity([scope, operation_id])

        def accepted_request(db):
            row = db.execute("""SELECT request_json,workspace_root,interpretation_json
                FROM knowledge_acquisitions WHERE key=:key""", {"key": key}).fetchone()
            if row:
                accepted = json.loads(row["request_json"])
                accepted["limits"] = asdict(AcquisitionLimits(**accepted["limits"]))
                if accepted != request:
                    raise UniverseConflict("conflict", "Acquisition identity already has a different request")
            if row and self.workspace_root and row["workspace_root"] not in {None, self.workspace_root}:
                raise UniverseConflict("conflict", "Acquisition is already bound to a different workspace")
            return row

        with self._db() as db:
            row = accepted_request(db)
        if (row is None or self.workspace_root and row["workspace_root"] is None or
                interpretation_spec is not None and row["interpretation_json"] is None):
            with self._db(write=True, owner=("knowledge-acquisition", key)) as db:
                row = accepted_request(db)
                if row is None:
                    db.execute("""INSERT INTO knowledge_acquisitions(key,scope_json,operation_id,request_json,workspace_root,
                        interpretation_json,interpretation_ready)
                        VALUES(:key,:scope,:operation_id,:request,:root,:interpretation,:ready)""",
                        dict(key=key, scope=encoded(scope), operation_id=operation_id, request=encoded(request), root=self.workspace_root,
                             interpretation=encoded(interpretation_spec) if interpretation_spec is not None else None,
                             ready=int(interpretation_spec is None and not interpretation_required)))
                    db.executemany("""INSERT INTO knowledge_acquisition_items(task_key,ordinal,progress_json)
                        VALUES(:key,:ordinal,:progress)""",
                        [dict(key=key, ordinal=index, progress=encoded({"source": source,
                            "settings": {"limits": request["limits"], "ocr_config": request.get("ocr_config")}}))
                            for index, source in enumerate(sources)])
                elif self.workspace_root and row["workspace_root"] is None:
                    db.execute("UPDATE knowledge_acquisitions SET workspace_root=:root,result_json=NULL,files_ready=0 WHERE key=:key",
                               dict(root=self.workspace_root, key=key))
                if row is not None and interpretation_spec is not None and row["interpretation_json"] is None:
                    db.execute("""UPDATE knowledge_acquisitions SET interpretation_json=:interpretation,interpretation_ready=0
                        WHERE key=:key""", dict(key=key, interpretation=encoded(interpretation_spec)))
        return (self.get(operation_id, scope=scope) if result_limit is None else
                self.items(operation_id, scope=scope, limit=result_limit))

    def acquire(self, sources, *, scope, operation_id, max_workers=4, interpretation_spec=None, interpretation_required=False):
        if not 1 <= max_workers <= 32:
            raise ValueError("max_workers must be 1..32")
        self.prepare(sources, scope=scope, operation_id=operation_id, interpretation_spec=interpretation_spec,
                     interpretation_required=interpretation_required)
        return self.resume(operation_id, scope=scope, max_workers=max_workers)

    def _work_pending(self, dialect, *, publish_files=None):
        if not (self.workspace_root if publish_files is None else publish_files):
            return "done=0"
        missing_files = " OR ".join(
            f"({json_text(dialect, 'result_json', name)} IS NOT NULL AND "
            f"{json_text(dialect, 'result_json', name, 'file')} IS NULL)"
            for name in ("material", "representation"))
        error = json_text(dialect, "result_json", "error", "code")
        return f"(done=0 OR (COALESCE({error},'')<>'file_conflict' AND ({missing_files})))"

    def _pending_ordinals(self, key, *, item_limit, batch_size):
        after, submitted = -1, 0
        while item_limit is None or submitted < item_limit:
            limit = batch_size if item_limit is None else min(batch_size, item_limit - submitted)
            with self._db() as db:
                rows = db.execute(f"""SELECT ordinal FROM knowledge_acquisition_items
                    WHERE task_key=:key AND ordinal>:after AND {self._work_pending(db.dialect)}
                    ORDER BY ordinal LIMIT :limit""", dict(key=key, after=after, limit=limit)).fetchall()
            if not rows:
                return
            for row in rows:
                after = row["ordinal"]
                submitted += 1
                yield after

    def _run(self, sources, *, scope, operation_id, max_workers, item_limit=None, result_limit=None):
        key = identity([scope, operation_id])
        with self._lock("task", key) as check_lock:
            max_workers = min(max_workers, len(sources))
            ordinals = self._pending_ordinals(key, item_limit=item_limit, batch_size=max_workers)
            with ThreadPoolExecutor(max_workers=max_workers, thread_name_prefix="knowledge-source") as workers:
                # Workers own their connections. Only matching source identities serialize.
                futures, exhausted = set(), False
                while futures or not exhausted:
                    check_lock()
                    while not exhausted and len(futures) < max_workers:
                        if self._control_state(key) != "active" or interruption_requested():
                            exhausted = True
                            break
                        index = next(ordinals, None)
                        if index is None:
                            exhausted = True
                        else:
                            futures.add(workers.submit(partial(copy_context().run, self._item), key, index, sources[index], scope, operation_id,
                                                       member_limit=64 if item_limit is not None else None))
                    if futures:
                        completed, futures = wait(futures, return_when=FIRST_COMPLETED)
                        for future in completed:
                            future.result()
            check_lock()
            self._finish(operation_id, scope)
            return (self.get(operation_id, scope=scope) if result_limit is None else
                    self.items(operation_id, scope=scope, limit=result_limit))

    def _finish(self, operation_id, scope):
        key = identity([scope, operation_id])
        pending = {"operation_id": operation_id, "scope": scope, "status": "pending"}
        with self._db() as db:
            # Only the terminal collector needs whole-import counts. Polling a
            # running parser must not rescan every completed material receipt.
            if db.execute("SELECT 1 FROM knowledge_acquisition_items WHERE task_key=:key AND done=0 LIMIT 1",
                          {"key": key}).fetchone():
                control = db.execute("SELECT control_state FROM knowledge_acquisitions WHERE key=:key",
                                     {"key": key}).fetchone()[0]
                return {**pending, "status": "pending" if control == "active" else control}
        with self._db(write=True, owner=("knowledge-acquisition", key)) as db:
            cached = db.execute("SELECT result_json IS NOT NULL AS cached,control_state FROM knowledge_acquisitions WHERE key=:key",
                                {"key": key}).fetchone()
            if cached["control_state"] != "active":
                pending["status"] = cached["control_state"]
            if cached["cached"]:
                return self._header(operation_id, scope, db)
            ready = db.execute(f"""UPDATE knowledge_acquisitions SET files_ready=1 WHERE key=:key
                AND NOT EXISTS(SELECT 1 FROM knowledge_acquisition_items
                    WHERE task_key=:key AND {self._work_pending(db.dialect)})""", {"key": key}).rowcount
            if not ready:
                return pending
            header = self._header(operation_id, scope, db)
            if header["status"] not in {"pending", "paused", "cancelled"}:
                db.execute("""UPDATE knowledge_acquisitions SET result_json=:result
                    WHERE key=:key AND result_json IS NULL""", dict(result=encoded(header), key=key))
        return header

    def get(self, operation_id, *, scope):
        scope = _scope(scope)
        with self._db() as db:
            key = identity([scope, operation_id])
            row = db.execute("SELECT result_json,workspace_root,files_ready,control_state FROM knowledge_acquisitions WHERE key=:key",
                             {"key": key}).fetchone()
            if row is None:
                raise KeyError(operation_id)
            if row["result_json"]:
                cached = json.loads(row["result_json"])
                if "items" in cached:
                    if row["control_state"] != "active":
                        cached["status"] = row["control_state"]
                    return cached
            rows = db.execute("""SELECT ordinal,result_json,done FROM knowledge_acquisition_items
                WHERE task_key=:key ORDER BY ordinal""", {"key": key}).fetchall()
        items = [json.loads(item["result_json"]) if item["result_json"] else {"ordinal": item["ordinal"], "status": "pending"} for item in rows]
        finished = sum(item["done"] for item in rows)
        ready = sum(item["status"] in {"ready", "downloaded"} for item in items)
        status = _status(len(items), finished, ready, any(item.get("material") for item in items),
                         files_pending=row["workspace_root"] and not row["files_ready"], control_state=row["control_state"])
        return {"operation_id": operation_id, "scope": scope, "status": status, "items": items,
                "total": len(items), "finished": finished}

    def _header(self, operation_id, scope, db):
        key = identity([scope, operation_id])
        row = db.execute("SELECT workspace_root,files_ready,control_state FROM knowledge_acquisitions WHERE key=:key",
                         {"key": key}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        status = json_text(db.dialect, "result_json", "status")
        material = json_text(db.dialect, "result_json", "material")
        counts = db.execute(f"""SELECT COUNT(*) AS total,COALESCE(SUM(done),0) AS finished,
            COUNT(CASE WHEN {status} IN ('ready','downloaded') THEN 1 END) AS ready,
            COUNT({material}) AS retained FROM knowledge_acquisition_items WHERE task_key=:key""",
            {"key": key}).fetchone()
        status = _status(counts["total"], counts["finished"], counts["ready"], counts["retained"],
                         files_pending=row["workspace_root"] and not row["files_ready"], control_state=row["control_state"])
        return {"operation_id": operation_id, "scope": scope, "status": status,
                "total": counts["total"], "finished": counts["finished"]}

    def summary(self, operation_id, *, scope):
        scope = _scope(scope)
        with self._db() as db:
            header = self._header(operation_id, scope, db)
            row = db.execute("SELECT rowid AS cursor FROM knowledge_acquisitions WHERE key=:key",
                             {"key": identity([scope, operation_id])}).fetchone()
        return {"cursor": row["cursor"], **header}

    def items(self, operation_id, *, scope, after=-1, limit=50, completed_only=False):
        """Read an ordinal page, including pending entries before acquisition finishes.

        Counts and status describe the whole operation, not the filtered page.
        next_after is the last returned ordinal (or after on an empty page);
        has_more describes matching rows currently available. With completed_only,
        earlier unfinished ordinals may complete later; changes() tracks those
        completions in delivery order when a durable incremental feed is needed.
        """
        scope = _scope(scope)
        if type(after) is not int or after < -1 or type(limit) is not int or not 1 <= limit <= 200:
            raise ValueError("after must be an integer >= -1 and limit must be 1..200")
        if not isinstance(completed_only, bool):
            raise ValueError("completed_only must be boolean")
        key = identity([scope, operation_id])
        with self._db() as db:
            header = self._header(operation_id, scope, db)
            completed = " AND done=1" if completed_only else ""
            rows = db.execute(f"""SELECT ordinal,result_json FROM knowledge_acquisition_items
                WHERE task_key=:key AND ordinal>:after{completed} ORDER BY ordinal LIMIT :limit""",
                dict(key=key, after=after, limit=limit + 1)).fetchall()
        items = [json.loads(item["result_json"]) if item["result_json"] else {"ordinal": item["ordinal"], "status": "pending"}
                 for item in rows[:limit]]
        return {**header, "items": items,
                "next_after": items[-1]["ordinal"] if items else after, "has_more": len(rows) > limit}

    def resume(self, operation_id, *, scope, max_workers=4, item_limit=None, result_limit=None):
        """Attempt up to item_limit unfinished items; None drains the saved request.

        Each eligible ordinal is attempted once per call, including saved items
        still awaiting workspace files. result_limit=None keeps the full get()
        shape; 1..200 returns the first items() page without loading a full cache.
        """
        scope = _scope(scope)
        if not 1 <= max_workers <= 32:
            raise ValueError("max_workers must be 1..32")
        if item_limit is not None and (type(item_limit) is not int or item_limit < 1):
            raise ValueError("item_limit must be a positive integer or None")
        if result_limit is not None and (type(result_limit) is not int or not 1 <= result_limit <= 200):
            raise ValueError("result_limit must be an integer in 1..200 or None")
        with self._db() as db:
            row = db.execute("""SELECT workspace_root,result_json IS NOT NULL AS cached,
                CASE WHEN result_json IS NULL THEN request_json END AS request_json
                FROM knowledge_acquisitions WHERE key=:key""", {"key": identity([scope, operation_id])}).fetchone()
        if row is None:
            raise KeyError(operation_id)
        if row["cached"]:
            return (self.get(operation_id, scope=scope) if result_limit is None else
                    self.items(operation_id, scope=scope, limit=result_limit))
        request = json.loads(row["request_json"])
        service = AcquisitionService(self.universe, self.state_path, AcquisitionLimits(**request["limits"]),
                                     OCRConfig(**request["ocr_config"]) if "ocr_config" in request else None,
                                     workspace_root=row["workspace_root"], gateway=self.gateway)
        return service._run(request["sources"], scope=scope, operation_id=operation_id, max_workers=max_workers,
                            item_limit=item_limit, result_limit=result_limit)

    def advance_item(self, operation_id, ordinal, *, scope):
        """Advance one retained source in the caller's worker slot; None collects handoffs."""
        scope = _scope(scope)
        key = identity([scope, operation_id])
        with self._db() as db:
            row = db.execute("SELECT workspace_root,control_state FROM knowledge_acquisitions WHERE key=:key",
                             {"key": key}).fetchone()
            if row is None:
                raise KeyError(operation_id)
            saved = db.execute(f"""SELECT {json_text(db.dialect, 'progress_json', 'source')} AS source,
                {json_text(db.dialect, 'progress_json', 'settings')} AS settings,
                {json_text(db.dialect, 'progress_json', 'parser_execution')} AS parser_execution
                FROM knowledge_acquisition_items WHERE task_key=:key AND ordinal=:ordinal""",
                {"key": key, "ordinal": ordinal}).fetchone() if ordinal is not None else None
            if row["control_state"] != "active" and not (saved and saved["parser_execution"]):
                return {"operation_id": operation_id, "scope": scope, "status": row["control_state"]}
            saved_source = saved["source"] if saved else None
            if saved_source is not None and saved["settings"]:
                settings = json.loads(saved["settings"])
                source = json.loads(saved_source)
            else:
                legacy_source = ("CAST(CAST(request_json AS jsonb)->'sources'->:ordinal AS TEXT)" if db.dialect == "postgresql"
                                 else "CAST(json_extract(request_json,'$.sources[' || :ordinal || ']') AS TEXT)")
                row = db.execute(f"""SELECT workspace_root,{json_text(db.dialect, 'request_json', 'limits')} AS limits,
                    {json_text(db.dialect, 'request_json', 'ocr_config')} AS ocr_config,
                    {legacy_source if ordinal is not None else 'NULL'} AS source
                    FROM knowledge_acquisitions WHERE key=:key""", {"key": key, "ordinal": ordinal}).fetchone()
                if row is not None:
                    settings = {"limits": json.loads(row["limits"]),
                                "ocr_config": json.loads(row["ocr_config"]) if row["ocr_config"] else None}
                    source = json.loads(row["source"]) if row["source"] else None
        if row is None:
            raise KeyError(operation_id)
        service = AcquisitionService(self.universe, self.state_path, AcquisitionLimits(**settings["limits"]),
            OCRConfig(**settings["ocr_config"]) if settings["ocr_config"] else None,
            workspace_root=row["workspace_root"], gateway=self.gateway, blocking_locks=False)
        if ordinal is not None:
            if source is None:
                raise KeyError(ordinal)
            try:
                service._item(key, ordinal, source, scope, operation_id, member_limit=64)
            except OperationBusy:
                pass
        return service._finish(operation_id, scope)

    def resume_parser_item(self, key, ordinal, execution_id, *, command_id, check_control):
        if self.gateway is None:
            return
        with self._db() as db:
            row = db.execute("SELECT progress_json FROM knowledge_acquisition_items WHERE task_key=:key AND ordinal=:ordinal",
                             {"key": key, "ordinal": ordinal}).fetchone()
            parent = db.execute("SELECT scope_json FROM knowledge_acquisitions WHERE key=:key", {"key": key}).fetchone()
        if row is None or parent is None:
            return
        scope = json.loads(parent["scope_json"])
        progress = json.loads(row["progress_json"])
        source = progress["source"]
        source_key = identity([scope, {k: v for k, v in source.items()
                                      if k not in {"parse", "parse_cursor", "ocr", "title", "material_type"}}])
        with self._lock("source", source_key) as check_source:
            with self._db() as db:
                row = db.execute("SELECT * FROM knowledge_acquisition_items WHERE task_key=:key AND ordinal=:ordinal",
                                 {"key": key, "ordinal": ordinal}).fetchone()
            progress, result = json.loads(row["progress_json"]), json.loads(row["result_json"] or "{}")
            retained = progress.get("parser_execution", {})
            failure = result.get("parsing", {}).get("error", {})
            if (not row["done"] or result.get("status") != "parse_failed"
                    or failure.get("code") not in {"parser_process", "parser_timeout"}
                    or retained.get("execution_id") != execution_id):
                return
            parser = result["parsing"]["parser"]
            material = progress["material"]
            cache_key = identity([scope, progress["fetch"]["sha256"], parser["fingerprint"]])
            cache_path = self.root / "parsed" / f"{cache_key}.json"
            request_path = cache_path.with_suffix(".execution.json")
            with self._lock("parse", cache_key) as check_parse:
                request = (json.loads(request_path.read_text(encoding="utf-8")) if request_path.exists() else retained.get("request") or
                    {"execution_id": execution_id, "source_ref": material["ref"], "scope": material["scope"],
                     "parser": parser, "limits": progress["settings"]["limits"]})
                from .parser_execution import resume
                request = resume(self.gateway, request, source_ref=material["ref"], scope=material["scope"],
                    failure=failure, operation_key=[key, ordinal, execution_id, command_id])
                if request is None:
                    return
                check_control()
                check_source()
                check_parse()
                atomic_json(request_path, request)
                for name in ("parsed", "parse_reused", "result"):
                    progress.pop(name, None)
                progress["parser_execution"] = {"path": str(request_path), "execution_id": request["execution_id"],
                                                "request": request}
                pending = {"status": "pending", "ordinal": ordinal, "source": result["source"],
                           "material": result.get("material"), "representation": result.get("representation")}
                with self._db(write=True, owner=("knowledge-item", f"{key}:{ordinal}")) as db:
                    db.execute("""UPDATE knowledge_acquisition_items SET progress_json=:progress,result_json=:result,
                        done=0,interpretation_ready=0 WHERE task_key=:key AND ordinal=:ordinal""",
                        {"key": key, "ordinal": ordinal, "progress": encoded(progress), "result": encoded(pending)})
                    db.execute("""UPDATE knowledge_acquisitions SET result_json=NULL,files_ready=0,interpretation_ready=0
                        WHERE key=:key""", {"key": key})

    def pending_acquisitions(self):
        with self._db() as db:
            return [{"operation_id": row["operation_id"], "scope": json.loads(row["scope_json"])}
                    for row in db.execute(f"""SELECT operation_id,scope_json FROM knowledge_acquisitions
                        WHERE {_PENDING_ACQUISITIONS} ORDER BY rowid""")]

    def pending(self, *, scope):
        with self._db() as db:
            return [row[0] for row in db.execute(f"""SELECT operation_id FROM knowledge_acquisitions
                WHERE scope_json=:scope AND {_PENDING_ACQUISITIONS} ORDER BY rowid""", {"scope": encoded(_scope(scope))})]

    def list(self, *, scope, before=None, limit=50):
        scope = _scope(scope)
        if not 1 <= limit <= 200 or (before is not None and before < 1):
            raise ValueError("limit must be 1..200 and before a positive cursor")
        with self._db() as db:
            where, values = scope_filter(db.dialect, "a.scope_json", scope, exact_scope=self.exact_scope)
            if before is not None:
                where += " AND a.rowid<:before"
                values["before"] = before
            values["limit"] = limit + 1
            rows = db.execute(f"""SELECT a.rowid AS cursor,a.operation_id,a.scope_json,
                CASE WHEN a.control_state<>'active' THEN a.control_state
                    ELSE COALESCE({json_text(db.dialect, 'a.result_json', 'status')},'pending') END AS status,
                {json_array_length(db.dialect, 'a.request_json', 'sources')} AS total,
                COALESCE({json_text(db.dialect, 'first.result_json', 'material', 'title')},
                         {json_text(db.dialect, 'first.progress_json', 'source', 'title')}) AS title,
                COALESCE({json_text(db.dialect, 'first.result_json', 'source', 'name')},
                         {json_text(db.dialect, 'first.progress_json', 'source', 'path')}) AS source_path,
                COALESCE({json_text(db.dialect, 'first.result_json', 'source', 'url')},
                         {json_text(db.dialect, 'first.progress_json', 'source', 'url')}) AS source_url,
                (SELECT COUNT(*) FROM knowledge_acquisition_items i WHERE i.task_key=a.key AND i.done=1) AS finished
                FROM knowledge_acquisitions a LEFT JOIN knowledge_acquisition_items first
                  ON first.task_key=a.key AND first.ordinal=0 WHERE {where}
                ORDER BY a.rowid DESC LIMIT :limit""", values).fetchall()
        items = [{"cursor": row["cursor"], "operation_id": row["operation_id"], "scope": json.loads(row["scope_json"]),
                  "status": row["status"], "total": row["total"], "finished": row["finished"],
                  "title": row["title"] or (Path(row["source_path"]).name if row["source_path"] else row["source_url"])}
                 for row in rows[:limit]]
        return {"items": items, "next_before": items[-1]["cursor"] if len(rows) > limit else None}

    def changes(self, *, scope, after=0, limit=50):
        scope = _scope(scope)
        if after < 0 or not 1 <= limit <= 200:
            raise ValueError("after must be nonnegative and limit must be 1..200")
        with self._db() as db:
            where, values = scope_filter(db.dialect, "scope_json", scope, exact_scope=self.exact_scope)
            rows = db.execute(f"""SELECT * FROM knowledge_acquisition_changes WHERE seq>:after AND {where}
                ORDER BY seq LIMIT :limit""", {**values, "after": after, "limit": limit + 1}).fetchall()
        items = [{"seq": row["seq"], "operation_id": row["operation_id"], "scope": json.loads(row["scope_json"]),
                  "result": json.loads(row["result_json"])} for row in rows[:limit]]
        return {"items": items, "next_after": items[-1]["seq"] if items else after, "has_more": len(rows) > limit}

    def _save_progress(self, key, index, progress, check_lock):
        check_lock()
        with self._db(write=True, owner=("knowledge-item", f"{key}:{index}")) as db:
            db.execute("UPDATE knowledge_acquisition_items SET progress_json=:progress WHERE task_key=:key AND ordinal=:ordinal",
                       dict(progress=encoded(progress), key=key, ordinal=index))

    def _fetch_attempt(self, source, stage, previous, cached, scope, progress):
        try:
            return self._fetch(source, stage, previous, cached, scope)
        except (URLError, *RETRYABLE_TRANSFER_ERRORS) as error:
            check_interruption()
            if isinstance(error, InterruptedError):
                raise
            if isinstance(error, URLError) and not (
                getattr(error, "code", None) in RETRYABLE_TRANSFER_CODES
                or isinstance(error.reason, RETRYABLE_TRANSFER_ERRORS)
            ):
                raise
            failures = progress.get("transfer_failures", 0) + 1
            progress["transfer_failures"] = failures
            if failures >= 3:
                cause = error.reason if isinstance(error, URLError) else error
                code = getattr(error, "code", None) or (
                    "source_timeout" if isinstance(cause, TimeoutError) else "source_disconnected")
                raise DownloadError(code, str(error)) from error
            raise

    def _head(self, object_id, scope, *, origin=None):
        try:
            items = self.universe.history(object_id, scope=scope, limit=1, origin=origin)["items"]
            return items[0] if items else None
        except UniverseNotFound:
            return None

    def _copy_ref(self, ref, path, scope):
        offset, digest = 0, hashlib.sha256()
        temporary = path.with_suffix(".part")
        try:
            with temporary.open("wb") as output:
                while True:
                    page = self.universe.read(ref, scope=scope, offset=offset, limit=1024 * 1024)
                    if self.limits.max_bytes is not None and page["total_bytes"] > self.limits.max_bytes:
                        raise DownloadError("size_limit", "Original exceeds max_bytes")
                    data = base64.b64decode(page["data_base64"], validate=True)
                    output.write(data)
                    digest.update(data)
                    offset += len(data)
                    if page["next_offset"] is None:
                        break
            if offset != page["total_bytes"] or digest.hexdigest() != page["object"]["sha256"]:
                raise DownloadError("integrity", "Original failed size/hash verification")
            temporary.replace(path)
            return page["object"]
        finally:
            temporary.unlink(missing_ok=True)

    def _fetch(self, source, stage, previous, cached, scope):
        if "url" in source:
            validators = cached.get("fetch") if cached and cached.get("material", {}).get("ref") == (previous or {}).get("ref") else None
            if validators is None and previous:
                validators = previous["metadata"].get("retrieval")
            fetched = wikimedia.fetch_source(source["url"], stage, self.limits, validators, gateway=self.gateway)
            if fetched is None:
                fetched = fetch_url(source["url"], stage, self.limits, validators, gateway=self.gateway)
            if fetched["revalidated"]:
                self._copy_ref(previous["ref"], stage, scope)
        elif "path" in source:
            path = Path(source["path"])
            if self.gateway is not None and self.workspace_root is not None:
                from .source_capture import workspace_path
                selected = workspace_path(self, path)
                before = self.gateway.observe_files([selected])["items"][0]
                with self.gateway.open_file(selected) as file:
                    length = file.headers.get("Content-Length")
                    fetched = copy_stream(file, stage, self.limits, expected=int(length) if length else None)
                after = self.gateway.observe_files([selected])["items"][0]
                if before.get("state") != "present" or before != after:
                    raise DownloadError("source_changed", "Source changed during capture")
            else:
                with path.open("rb") as file:
                    before = os.fstat(file.fileno())
                    if not stat.S_ISREG(before.st_mode):
                        raise DownloadError("not_file", "Source must be a regular file")
                    fetched = copy_stream(file, stage, self.limits, expected=before.st_size)
                    after = os.fstat(file.fileno())
                if (before.st_mtime_ns, before.st_size) != (after.st_mtime_ns, after.st_size):
                    raise DownloadError("source_changed", "Source changed during capture")
            fetched.update(filename=path.name, media_type=mimetypes.guess_type(path.name)[0] or "application/octet-stream")
        else:
            original = previous or self.universe.read(source["ref"], scope=scope, limit=1)["object"]
            if self.limits.max_bytes is not None and original["size_bytes"] > self.limits.max_bytes:
                raise DownloadError("size_limit", "Original exceeds max_bytes")
            filename = (original.get("metadata", {}).get("retrieval") or {}).get("filename")
            if not filename:
                media = original["media_type"].split(";", 1)[0].strip().lower()
                suffix = mimetypes.guess_extension(media) if media != "application/octet-stream" else None
                filename = "material" + suffix if suffix else original["title"]
            fetched = {"sha256": original["sha256"], "size_bytes": original["size_bytes"],
                       "filename": filename, "media_type": original["media_type"]}
        if source.get("media_type"):
            fetched["media_type"] = source["media_type"]
        return fetched

    def _parse_header(self, material, stage, scope):
        if stage.exists():
            return stage
        header = stage.parent / "header"
        if not header.exists():
            page = self.universe.read(material["ref"], scope=scope, limit=512)
            if page["object"]["ref"] != material["ref"] or page["object"]["sha256"] != material["sha256"]:
                raise DownloadError("integrity", "Parser header differs from its retained source")
            temporary = header.with_suffix(".part")
            temporary.write_bytes(base64.b64decode(page["data_base64"], validate=True))
            temporary.replace(header)
        return header

    def _text_state(self, material, cached, parser):
        if not cached or cached.get("material", {}).get("ref") != material["ref"]:
            return None
        return parsing.text_checkpoint(parser, cached.get("text_state"))

    def _text_options(self, material, scope, cached, parser):
        state = self._text_state(material, cached, parser)
        if state is None:
            return {}
        client = self.universe
        return {"text_state": state, "text_source": {"ref": material["ref"], "client": {
            "data_dir": str(client.data_dir), "executable": str(client.executable), "origin": client.origin,
            "scope": scope, "exact_scope": client.exact_scope, "timeout": client.timeout,
            "storage": asdict(client.storage) if client.storage is not None else None}}}

    def _remember_text(self, source, source_key, scope, material, fetched, parsed, cached, check_lock):
        state = parsed.get("_text_state")
        if state is not None:
            old = (cached or {}).get("text_state")
            newer = (old and (cached or {}).get("material", {}).get("ref") == material["ref"]
                     and old["cursor"]["parser_fingerprint"] == state["cursor"]["parser_fingerprint"]
                     and old["cursor"]["character"] >= state["cursor"]["character"])
            if not newer:
                # Seed the existing ref-source cache after an initial path/URL
                # capture. A later ref reader owns updates under its source lock.
                ref_key = source_key if "ref" in source else identity([scope, {"ref": material["ref"]}])
                conflict = "DO UPDATE SET value_json=excluded.value_json" if "ref" in source else "DO NOTHING"
                check_lock()
                with self._db(write=True, owner=("knowledge-source", ref_key)) as db:
                    db.execute(f"""INSERT INTO knowledge_source_cache(key,value_json) VALUES(:key,:value)
                        ON CONFLICT(key) {conflict}""", dict(key=ref_key, value=encoded({
                            "material": material, "fetch": fetched, "text_state": state})))
        # Checkpoints are private I/O receipts, not new publication identities.
        return {name: value for name, value in parsed.items() if name != "_text_state"}

    def _item(self, key, index, source, scope, operation_id, *, member_limit=None):
        source_key = identity([scope, {k: v for k, v in source.items() if k not in {"parse", "parse_cursor", "ocr", "title", "material_type"}}])
        with self._lock("source", source_key) as check_lock:
            with self._db() as db:
                row = db.execute("SELECT * FROM knowledge_acquisition_items WHERE task_key=:key AND ordinal=:ordinal",
                                 dict(key=key, ordinal=index)).fetchone()
                control = db.execute("SELECT control_state FROM knowledge_acquisitions WHERE key=:key",
                                     {"key": key}).fetchone()[0]
                progress = json.loads(row["progress_json"])
                # A retained native parser is already admitted and must reach its
                # save boundary even when its parent no longer admits new items.
                if control != "active" and not progress.get("parser_execution"):
                    return
                cached = db.execute("SELECT value_json FROM knowledge_source_cache WHERE key=:key", {"key": source_key}).fetchone()
            if row["done"]:
                saved = json.loads(row["result_json"])
                published = all(not saved.get(name) or saved[name].get("file") for name in ("material", "representation"))
                if not self.workspace_root or published or (saved.get("error") or {}).get("code") == "file_conflict":
                    return
            if "source" not in progress or "settings" not in progress:
                progress["source"] = source
                progress["settings"] = {"limits": asdict(self.limits),
                                        "ocr_config": asdict(self.ocr_config) if self.ocr_config else None}
                self._save_progress(key, index, progress, check_lock)
            directory = self.root / "staging" / key / str(index)
            directory.mkdir(parents=True, exist_ok=True)
            stage = directory / "original"
            try:
                if row["done"]:
                    result = json.loads(row["result_json"])
                elif "result" in progress:
                    result = progress["result"]
                elif ("collection" in progress and not progress["collection"].get("archive")
                      or "fetch" not in progress and "path" in source and self._source_is_directory(source)):
                    from .collections import capture
                    result = capture(self, key, index, source, scope, source_key, progress, directory, check_lock,
                                     member_limit=member_limit)
                else:
                    result = self._process(key, index, source, scope, source_key, progress, stage,
                                           json.loads(cached[0]) if cached else None, check_lock, member_limit=member_limit)
                if result is None:
                    result = {"status": "pending", "material": progress.get("material"), "representation": None}
                    done = False
                else:
                    progress["result"] = result
                    self._save_progress(key, index, progress, check_lock)
                    if self.workspace_root:
                        from .files import MaterialFiles
                        result = MaterialFiles(self.universe, self.state_path, self.workspace_root).publish_result(
                            result, scope=scope, source_path=None if result.get("collection") else source.get("path"))
                    done = True
            except DownloadError as error:
                result = {"status": "download_failed", "material": progress.get("material"), "representation": None,
                          "error": {"code": getattr(error, "code", type(error).__name__), "message": str(error)[:1000]}}
                done = True
            except (HarnessError, UniverseError, OSError, subprocess.TimeoutExpired) as error:
                # Publication may already have committed. Replay its frozen command, not the download.
                result = {"status": "retryable_error", "material": progress.get("material"), "representation": None,
                          "error": {"code": getattr(error, "code", type(error).__name__), "message": str(error)[:1000]}}
                done = isinstance(error, UniverseConflict) and error.code == "file_conflict"
                if done:
                    # An edited public destination needs a human/new operation,
                    # not an external-tool call left pending indefinitely.
                    result = {**progress["result"], "status": "partial", "error": result["error"]}
            result.update(ordinal=index, source=_provenance(source))
            check_lock()
            with self._db(write=True, owner=("knowledge-item", f"{key}:{index}")) as db:
                changed = db.execute("""UPDATE knowledge_acquisition_items SET result_json=:result,
                    done=:done,progress_json=:progress
                    WHERE task_key=:key AND ordinal=:ordinal""",
                    dict(result=encoded(result), done=int(done), progress=encoded(progress), key=key, ordinal=index)).rowcount
                if done and changed and (not row["done"] or row["result_json"] != encoded(result)):
                    db.execute("""INSERT INTO knowledge_acquisition_changes(scope_json,operation_id,ordinal,result_json)
                        VALUES(:scope,:operation_id,:ordinal,:result)""",
                        dict(scope=encoded(scope), operation_id=operation_id, ordinal=index, result=encoded(result)))
            if done:
                stage.unlink(missing_ok=True)
                if "collection" in progress:
                    from .collections import release_staging
                    release_staging(directory)

    def _source_is_directory(self, source):
        if self.gateway is not None and self.workspace_root is not None:
            from .source_capture import workspace_path
            return self.gateway.file_stat(workspace_path(self, source["path"]))["kind"] == "directory"
        return Path(source["path"]).is_dir()

    def _process(self, key, index, source, scope, source_key, progress, stage, cached, check_lock, *, member_limit=None):
        material_id = f"knowledge-source-{source_key}"
        if "fetch" not in progress:
            try:
                check_interruption()
                previous = self._head(material_id, scope) if "ref" not in source else self.universe.read(source["ref"], scope=scope, limit=1)["object"]
                fetched = self._fetch_attempt(source, stage, previous, cached, scope, progress)
            except RETRYABLE_TRANSFER_ERRORS:
                raise
            except URLError as error:
                check_interruption()
                if (getattr(error, "code", None) in RETRYABLE_TRANSFER_CODES
                        or isinstance(error.reason, RETRYABLE_TRANSFER_ERRORS)):
                    raise
                raise DownloadError(getattr(error, "code", type(error).__name__), str(error)) from error
            except (OSError, ValueError, UniverseNotFound) as error:
                check_interruption()
                raise DownloadError(getattr(error, "code", type(error).__name__), str(error)) from error
            progress.update(fetch=fetched, previous=previous, captured_at=datetime.now(timezone.utc).isoformat())
            self._save_progress(key, index, progress, check_lock)
        fetched, previous = progress["fetch"], progress["previous"]
        material_reused = bool(previous and previous["sha256"] == fetched["sha256"] and previous["media_type"] == fetched["media_type"]
            and ("title" not in source or source["title"] == previous["title"])
            and ("material_type" not in source or source["material_type"] == previous["metadata"].get("material_type")))
        if "material" not in progress:
            if material_reused or "ref" in source:
                material = previous
            else:
                check_lock()
                material = self.universe.publish(command_id=f"knowledge-acquire:{key}:{index}:original", scope=scope,
                    kind="material", title=source.get("title") or fetched.get("wikimedia", {}).get("title")
                        or document_title(stage, fetched) or fetched["filename"],
                    source_path=stage, media_type=fetched["media_type"],
                    object_id=material_id, expected_version=previous["ref"]["version_id"] if previous else None,
                    metadata={"retrieval": fetched, "captured_at": progress["captured_at"],
                              **({"material_type": source["material_type"]} if "material_type" in source else {})},
                    sources=[_provenance(source)])
            progress["material"] = material
            self._save_progress(key, index, progress, check_lock)
        material = progress["material"]
        entry = {"material": material, "fetch": fetched}
        if "ref" not in source and cached != entry and self._head(material_id, scope)["ref"] == material["ref"]:
            check_lock()
            with self._db(write=True, owner=("knowledge-source", source_key)) as db:
                db.execute("""INSERT INTO knowledge_source_cache(key,value_json) VALUES(:key,:value)
                    ON CONFLICT(key) DO UPDATE SET value_json=excluded.value_json""",
                    dict(key=source_key, value=encoded(entry)))
        result = {"material": material, "representation": None, "status": "downloaded",
                  "retrieval": fetched, "captured_at": progress["captured_at"],
                  "reused": {"material": material_reused, "parse": False}, "changed": not material_reused}
        if material.get("metadata", {}).get("collection"):
            from .collections import description
            return {**result, "collection": description(material)}
        if not source["parse"]:
            return result
        from .archive_source import archive_format
        archive = archive_format(fetched["filename"], fetched["media_type"])
        if archive:
            if source.get("parse_cursor"):
                return {**result, "status": "parse_failed", "parsing": {"status": "parse_failed", "error": {
                    "code": "invalid_parse_cursor", "message": "Archive members continue through their retained collection, not text parse positions"}}}
            from .archive_capture import capture
            if not stage.exists():
                self._copy_ref(material["ref"], stage, scope)
            return capture(self, key, index, progress, stage, scope, check_lock, result, archive, member_limit=member_limit)
        ocr_config = self.ocr_config
        if "ocr" in source:
            ocr_config = replace(ocr_config or OCRConfig(), mode=source["ocr"])
        if "parsed" not in progress:
            try:
                from .parse_cache import retained_parser
                parser = retained_parser(progress.get("parser_execution")) or parsing.descriptor(self._parse_header(material, stage, scope), fetched["filename"],
                    fetched["media_type"], self.limits, ocr_config,
                    cursor=source.get("parse_cursor"), source_sha256=fetched["sha256"])
            except ValueError as error:
                return {**result, "status": "parse_failed", "parsing": {"status": "parse_failed",
                    "error": {"code": "invalid_parse_cursor", "message": str(error)}}}
            cache_key = identity([scope, fetched["sha256"], parser["fingerprint"]])
            parse_path = self.root / "parsed" / f"{cache_key}.json"
            parse_path.parent.mkdir(exist_ok=True)
            with self._lock("parse", cache_key) as check_parse_lock:
                native_pending = parse_path.with_suffix(".execution.json").exists()
                if native_pending and progress.get("parser_execution") and self.gateway is None:
                    return None
                if self.gateway is not None and (native_pending or not parse_path.exists()):
                    from .parse_cache import advance
                    def retain(request):
                        if progress.get("parser_execution") != request:
                            progress["parser_execution"] = request
                            self._save_progress(key, index, progress, check_lock)
                    previous_execution = (progress.get("parser_execution") or {}).get("execution_id")
                    parsed = advance(self.gateway, material, parser, self.limits, parse_path,
                        operation_key=[cache_key, key, index, previous_execution], check_lock=check_parse_lock,
                        retain=retain, retained=progress.get("parser_execution"),
                        text_state=self._text_state(material, cached, parser))
                    if parsed is None:
                        return None
                elif parse_path.exists():
                    parsed = json.loads(parse_path.read_text(encoding="utf-8"))
                    result["reused"]["parse"] = True
                else:
                    options = self._text_options(material, scope, cached, parser)
                    if not options and not stage.exists():
                        self._copy_ref(material["ref"], stage, scope)
                    if parser["format"] == "xlsx":
                        options["cache_dir"] = self.root / "parsed" / "rows" / identity(scope)
                    parsed = parsing.extract(stage, parser, self.limits, **options)
                if parsed.get("_source_error"):
                    from .parse_cache import release
                    release(parse_path, progress.get("parser_execution"), check_lock=check_parse_lock)
                    raise UniverseError(parsed["_source_error"]["code"], parsed["_source_error"]["message"])
                if (not result["reused"]["parse"] and parsed["status"] in {"ready", "partial"}
                        and not parsed.get("error") and not parsed.get("ocr", {}).get("issues")):
                    check_parse_lock()
                    atomic_json(parse_path, parsed)
                frozen = stage.parent / "parsed.json"
                check_parse_lock()
                check_lock()
                atomic_json(frozen, parsed)
                progress.update(parsed=str(frozen), parse_reused=result["reused"]["parse"])
                self._save_progress(key, index, progress, check_lock)
                from .parse_cache import release
                release(parse_path, progress.get("parser_execution"), check_lock=check_parse_lock)
        else:
            parsed = json.loads(Path(progress["parsed"]).read_text(encoding="utf-8"))
            result["reused"]["parse"] = progress["parse_reused"]
            if progress.get("parser_execution"):
                from .parse_cache import release
                cache_key = identity([scope, fetched["sha256"], parsed["parser"]["fingerprint"]])
                parse_path = self.root / "parsed" / f"{cache_key}.json"
                with self._lock("parse", cache_key) as check_parse_lock:
                    release(parse_path, progress["parser_execution"], check_lock=check_parse_lock)
        from .parse_result import normalize_result
        parsed = normalize_result(parsed)
        parsed = self._remember_text(source, source_key, scope, material, fetched, parsed, cached, check_lock)
        report = {k: v for k, v in parsed.items() if k not in {"text", "units"}}
        result.update(status=parsed["status"], parsing=report)
        if not parsed["text"].strip():
            return result
        publication = identity([material["ref"], parsed["parser"]["fingerprint"], identity(parsed)])
        if "representation" not in progress:
            if "representation_reused" not in progress:
                progress["representation_reused"] = self._head(f"knowledge-text-{publication}", scope) is not None
                self._save_progress(key, index, progress, check_lock)
            check_lock()
            progress["representation"] = self.universe.publish(command_id=f"knowledge-parse:{publication}", scope=scope,
                kind="representation", object_id=f"knowledge-text-{publication}", title=parsed.get("title") or material["title"],
                text=parsed["text"], sources=[{"ref": material["ref"], "parser": parsed["parser"]}],
                metadata={"parsing": report, "units": parsed.get("units", [])},
                relations=[{"predicate": "derived_from", "target": material["ref"]}])
            self._save_progress(key, index, progress, check_lock)
        representation = progress["representation"]
        result["reused"]["representation"] = progress["representation_reused"]
        result["changed"] = result["changed"] or not progress["representation_reused"]
        # Bounded overlapping parts make the complete extracted view searchable
        # through Universe's existing capped text index, without a second index.
        part_count = 0
        for number, start in enumerate(range(0, len(parsed["text"]), 15800)):
            end = min(start + 16000, len(parsed["text"]))
            check_lock()
            self.universe.publish(command_id=f"knowledge-part:{publication}:{number}", scope=scope,
                kind="representation_part", title=representation["title"], text=parsed["text"][start:end],
                sources=[{"ref": material["ref"]}],
                metadata={"material_ref": material["ref"], "representation_ref": representation["ref"],
                          "start": start, "end": end, "parsing": report,
                          "locations": [unit for unit in parsed.get("units", []) if unit["end"] > start and unit["start"] < end]},
                relations=[{"predicate": "part_of", "target": representation["ref"]}])
            part_count += 1
            if end == len(parsed["text"]):
                break
        result.update(representation=representation, parts=part_count)
        return result

    def query(self, query="", *, scope, cursor=None, limit=20, syntax="literal", include_history=False,
              category=None, include_content=True):
        scope = _scope(scope)
        if not 1 <= limit <= 100 or syntax not in {"literal", "fts"}:
            raise ValueError("query requires limit 1..100 and literal or fts syntax")
        terms = re.findall(r"\w+", query, re.UNICODE)
        expression = " AND ".join('"' + term + '"' for term in terms) if syntax == "literal" else query
        if query.strip() and not expression:
            raise ValueError("Query contains no searchable terms")
        hits = []
        # Universe selects source versions at this cursor's immutable cut.
        # Reading today's head here would drop frozen sources during pagination.
        options = {"category": category} if category is not None else {}
        page = self.universe.find(expression, scope=scope, kind="representation_part", cursor=cursor, limit=limit,
                                  current_sources_only=not include_history, **options)
        if not include_content:
            return {**page, "query": query, "syntax": syntax, "content_included": False,
                    "coverage": "Acquired text-view metadata at the retained catalog cut; source parsing coverage is preserved."}
        contents = self.universe.read_bytes_many((item["ref"] for item in page["items"]), scope=scope)
        for item, content in zip(page["items"], contents):
            text = content.decode("utf-8")
            position = min((found for term in terms if (found := text.casefold().find(term.casefold())) >= 0), default=0)
            start = max(0, position - 150)
            hits.append({**item, "excerpt": text[start:start + 1000], "excerpt_start": item["metadata"]["start"] + start})
        return {**page, "items": hits, "query": query, "syntax": syntax,
                "coverage": "Acquired text views only; inspect each parsing status. Not semantic or Internet search."}
