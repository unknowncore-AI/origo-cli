"""Readable snapshots of published understanding and its continuing memory.

Dreaming owns current readable views; Universe owns exact versions. Runtime CAS
preserves human edits. MaterialFiles only retires legacy immutable-copy bindings.
"""
from contextlib import closing
from hashlib import sha256
from itertools import count
import json
from pathlib import Path
import unicodedata
from urllib.parse import quote, unquote

from ..client import HarnessError
from ..database import connect, local_path, migrate, transaction
from ..knowledge.client import UniverseConflict, UniverseNotFound
from ..knowledge.files import MaterialFiles, _filename
from ..storage.locks import operation_lock
from ..storage.sql import json_text
from ..ttcs._runs import digest, encode


ROOT = "Universe/dreaming"
LEGACY_ROOT = "usr/universe/dreaming"


def project_name(title):
    name = unicodedata.normalize("NFC", title)
    name = "".join("_" if c in '<>:"/\\|?*' or ord(c) < 32 else c for c in name).strip(" .") or "Project"
    if name.split(".")[0].upper() in {"CON", "PRN", "AUX", "NUL", *(f"{p}{n}" for p in ("COM", "LPT") for n in range(1, 10))}:
        name = "Project " + name
    while len(name.encode("utf-8")) > 160:
        name = name[:-1]
    return name


class DreamingFiles:
    projection_schema = "dreaming-current-files.v1"

    def __init__(self, universe, gateway, state_path, material_state_path, *, project_title):
        self.universe, self.gateway = universe, gateway
        self.state_path, self.material_state_path = state_path, material_state_path
        self.project_title = project_title

    def _directory(self, scope, root):
        key = digest([str(root), scope])
        with transaction(self.state_path) as db:
            saved = db.execute("SELECT directory FROM dreaming_file_roots WHERE key=:key", {"key": key}).fetchone()
        if saved:
            return self._canonical_directory(key, saved["directory"], root)
        project = scope.get("project_id")
        name = project_name(self.project_title(scope)) if project else None
        # Only initial naming shares this short transaction. Publication I/O is
        # coordinated per content by MaterialFiles, never across an entire user.
        with transaction(self.state_path, write=True, owner=("dreaming-file-roots", str(root))) as db:
            saved = db.execute("SELECT directory FROM dreaming_file_roots WHERE key=:key", {"key": key}).fetchone()
            if saved:
                return saved["directory"]
            base = ROOT
            if (root / LEGACY_ROOT).is_dir() and (root / LEGACY_ROOT).resolve() != (root / ROOT).resolve():
                base = LEGACY_ROOT
            for number in count(1):
                directory = f"{base}/projects/{name}" + (f" ({number})" if number > 1 else "") if project else base
                path_key = digest([str(root), directory.casefold()])
                if db.execute("SELECT key FROM dreaming_file_roots WHERE path_key=:path", {"path": path_key}).fetchone():
                    if not project:
                        raise ValueError("This Dreaming directory belongs to another user workspace")
                    continue
                if project and (root / directory).exists():
                    continue
                db.execute("""INSERT INTO dreaming_file_roots(key,scope,workspace_root,directory,path_key)
                    VALUES(:key,:scope,:root,:directory,:path)""",
                    {"key": key, "scope": encode(scope), "root": str(root), "directory": directory, "path": path_key})
                return directory

    def _canonical_directory(self, key, directory, root):
        # The installer moves the tree while services are stopped. Existing
        # references stay valid through its alias; publication adopts the new path.
        if directory != LEGACY_ROOT and not directory.startswith(LEGACY_ROOT + "/"):
            return directory
        canonical = ROOT + directory[len(LEGACY_ROOT):]
        if not (root / directory).exists() or (root / directory).resolve() != (root / canonical).resolve():
            return directory
        with transaction(self.state_path, write=True, owner=("dreaming-file-roots", str(root))) as db:
            db.execute("""UPDATE dreaming_file_roots SET directory=:directory,path_key=:path WHERE key=:key""",
                       {"key": key, "directory": canonical, "path": digest([str(root), canonical.casefold()])})
        return canonical

    def prepare(self, scope, workspace_root):
        directory = self._directory(scope, Path(workspace_root).resolve())
        self.gateway.ensure_directory(directory + "/workspace")
        return directory + "/workspace"

    def locations(self, scope, workspace_root, job_id, working_directory, *, existing=True):
        root = Path(workspace_root).resolve()
        key = digest([str(root), scope])
        with transaction(self.state_path) as db:
            row = db.execute("""SELECT r.directory,j.rowid AS position FROM dreaming_file_roots r
                JOIN dreaming_jobs j ON j.job_id=:job_id WHERE r.key=:key""",
                {"key": key, "job_id": job_id}).fetchone()
        directory = row["directory"] if row else None
        path = directory + f"/trace/job-{row['position']:06d}.json" if directory else None
        return {"directory": directory, "workspace": working_directory,
                "index_uri": "workspace:///" + quote(path, safe="/")
                if path and (not existing or (root / path).is_file()) else None}

    def queue_trace(self, job, workspace_root):
        self._directory(job["scope"], Path(workspace_root).resolve())
        locations = self.locations(job["scope"], workspace_root, job["job_id"], job["trace"]["workspace"], existing=False)
        path = unquote(locations["index_uri"].removeprefix("workspace:///"))
        self._queue_trace(job, path)
        return self.locations(job["scope"], workspace_root, job["job_id"], job["trace"]["workspace"])

    def _queue_trace(self, job, index_path):
        from .trace import index
        with transaction(self.state_path, write=True, owner=("dreaming-trace", job["job_id"])) as db:
            command = "dreaming-index:" + digest(job["job_id"])
            payload = encode({"dreaming_job_id": job["job_id"], "index_path": index_path, "index": index(job)})
            db.execute("""INSERT INTO auxiliary_commands(command_id,owner,branch_id,operation,payload)
                VALUES(:id,:owner,'index','trace_export',:payload)
                ON CONFLICT(command_id) DO UPDATE SET payload=excluded.payload,delivered=0
                WHERE auxiliary_commands.payload!=excluded.payload""",
                {"id": command, "owner": "dreaming:" + job["job_id"], "payload": payload})
            for ordinal, run in enumerate(job["trace"]["runs"], 1):
                if not run.get("run_id"):
                    continue
                binding = db.execute("SELECT owner,branch_id FROM auxiliary_runs WHERE run_id=:run",
                                     {"run": run["run_id"]}).fetchone()
                payload = {"dreaming_job_id": job["job_id"], "native_run_id": run["run_id"],
                    "directory": index_path.removesuffix(".json") + f"/Run-{ordinal:06d}",
                    "through_event": (None if run.get("status") in {"completed", "failed", "cancelled"}
                                      and not run.get("events_complete") else run.get("event_cursor")),
                    "branch_id": run["branch_id"],
                    "source_run_id": run.get("source_run_id"),
                    "actor": "ContextOrganizer" if run.get("source_run_id") else "Dreaming"}
                command = "dreaming-trace:" + digest([job["job_id"], run["run_id"]])
                old = db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id", {"id": command}).fetchone()
                if old:
                    saved = json.loads(old["payload"])
                    for field in ("projection", "legacy_source"):
                        if field in saved:
                            payload[field] = saved[field]
                    if saved.get("through_event") is not None and payload["through_event"] is not None:
                        payload["through_event"] = max(saved["through_event"], payload["through_event"])
                    if saved != payload:
                        db.execute("UPDATE auxiliary_commands SET payload=:payload,delivered=0 WHERE command_id=:id",
                                   {"id": command, "payload": encode(payload)})
                else:
                    db.execute("""INSERT INTO auxiliary_commands(command_id,owner,branch_id,operation,payload)
                        VALUES(:id,:owner,:branch,'trace_export',:payload)""", {"id": command, "owner": binding["owner"],
                        "branch": binding["branch_id"], "payload": encode(payload)})

    def trace_pending(self, job_id):
        with transaction(self.state_path) as db:
            key = json_text(db.dialect, "payload", "dreaming_job_id")
            return bool(db.execute(f"""SELECT 1 FROM auxiliary_commands WHERE operation='trace_export'
                AND delivered=0 AND {key}=:job LIMIT 1""", {"job": job_id}).fetchone())

    def pending_ids(self):
        with transaction(self.state_path) as db:
            key = json_text(db.dialect, "payload", "dreaming_job_id")
            return [row["job_id"] for row in db.execute(f"""SELECT {key} AS job_id
                FROM auxiliary_commands WHERE operation='trace_export' AND delivered=0 AND {key} IS NOT NULL
                GROUP BY {key} ORDER BY MIN(ordinal)""").fetchall()]

    def flush_trace(self, job):
        from ..trace_native import legacy_index, project, remove_legacy
        locks = local_path(self.state_path).with_name(local_path(self.state_path).name + ".files")
        key = digest([job["trace"]["directory"], job["job_id"], "native-trace"])
        with operation_lock(self.state_path, locks / (key + ".lock"), "dreaming-native-trace", key) as check:
            with transaction(self.state_path) as db:
                target = json_text(db.dialect, "payload", "dreaming_job_id")
                commands = db.execute(f"""SELECT command_id,payload FROM auxiliary_commands
                    WHERE operation='trace_export' AND delivered=0 AND {target}=:job ORDER BY ordinal""",
                    {"job": job["job_id"]}).fetchall()
            for command in commands:
                payload = json.loads(command["payload"])
                if "index_path" in payload:
                    body = json.dumps(payload["index"], ensure_ascii=False, indent=2) + "\n"
                    previous = self._read(payload["index_path"])
                    if previous != body:
                        if previous is None:
                            self.gateway.ensure_directory(str(Path(payload["index_path"]).parent))
                        self.gateway.write_text(payload["index_path"], body,
                            expected_sha256=sha256(previous.encode()).hexdigest() if previous is not None else "")
                    with transaction(self.state_path, write=True, owner=("dreaming-trace", job["job_id"])) as db:
                        check()
                        db.execute("""UPDATE auxiliary_commands SET delivered=1
                            WHERE command_id=:command_id AND payload=:payload""", dict(command))
                    continue
                previous = payload.get("projection")
                legacy = legacy_index(self.gateway, payload["directory"], payload["native_run_id"]) if previous is None else None
                result = project(self.gateway, payload["directory"], payload["native_run_id"],
                    payload["through_event"], actor=payload["actor"], check=check,
                    previous=previous or (legacy["index"] if legacy else None), refresh_readme=bool(legacy),
                    source={"job_id": job["job_id"], "branch_id": payload["branch_id"],
                            "source_run_id": payload.get("source_run_id")})
                result["legacy_source"] = payload.get("legacy_source") or (legacy["legacy_source"] if legacy else None)
                self._ack_trace(job["job_id"], command, result, check)
                if result["legacy_source"]:
                    remove_legacy(self.gateway, result["legacy_source"], "trace-index-migration:" + command["command_id"])
                    self._ack_trace(job["job_id"], command, result, check, cleaned=True)

    def _ack_trace(self, job_id, command, result, check, *, cleaned=False):
        admitted = json.loads(command["payload"])
        with transaction(self.state_path, write=True, owner=("dreaming-trace", job_id)) as db:
            check()
            current = db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id", {"id": command["command_id"]}).fetchone()
            payload = json.loads(current["payload"])
            payload["projection"] = result["index"]
            if result.get("legacy_source"):
                if cleaned:
                    payload.pop("legacy_source", None)
                else:
                    payload["legacy_source"] = result["legacy_source"]
            through = payload.get("through_event")
            done = (not payload.get("legacy_source") and payload["directory"] == admitted["directory"]
                    and ((through is None and admitted.get("through_event") is None)
                         or through is not None and result["through_event"] >= through))
            db.execute("""UPDATE auxiliary_commands SET payload=:payload,delivered=:done WHERE command_id=:id""",
                       {"id": command["command_id"], "payload": encode(payload), "done": int(done)})

    def publish(self, job, publication, ref):
        scope = job["scope"]
        root = Path(self.gateway.capabilities()["workspace_root"]).resolve()
        directory = self._directory(scope, root)
        with closing(connect(self.material_state_path)) as db:
            migrate(db, "knowledge_0004")
        files = MaterialFiles(self.universe, self.material_state_path, root, directory=directory)
        key = digest([str(root), scope, job["topic"]])
        locks = local_path(self.state_path).with_name(local_path(self.state_path).name + ".files")
        with operation_lock(self.state_path, locks / (key + ".lock"), "dreaming-file", key) as check:
            summary = self._latest(ref["object_id"], scope, origin=ref["origin"])
            if not summary or summary["ref"] != ref:
                raise UniverseConflict("file_conflict", "A newer publication owns the current files; read this exact version through Universe")
            memory = self._memory(job, publication, ref)
            self.gateway.ensure_directory(directory)
            result = {"schema": self.projection_schema}
            for part, record in (("summary", summary), ("working_memory", memory)):
                result[part] = self._current(files, job, ref, part, record, check)
            return result

    def _latest(self, object_id, scope, *, origin=None):
        try:
            page = self.universe.history(object_id, scope=scope, origin=origin, limit=1)
        except UniverseNotFound:
            return None
        return self.universe.read(page["items"][0]["ref"], scope=scope, limit=1)["object"] if page["items"] else None

    def _memory(self, job, publication, ref):
        command = publication["operation_id"] + ":working-memory"
        receipt = self.universe.publication_receipt(command, scope=job["scope"])
        if receipt:
            if receipt["kind"] != "memory_working" or not any(source.get("ref") == ref for source in receipt["sources"]):
                raise UniverseConflict("file_conflict", "Working-memory receipt belongs to a different publication")
            return receipt
        saved = (job.get("publication_files") or {}).get("working_memory", {}).get("ref")
        if saved:
            return self.universe.read(saved, scope=job["scope"], limit=1)["object"]
        with transaction(self.state_path) as db:
            operation = json_text(db.dialect, "publication_request", "operation_id")
            row = db.execute(f"""SELECT {operation} AS operation_id,publication_files FROM dreaming_jobs
                WHERE scope_key=:scope AND topic=:topic AND memory_revision<:revision
                  AND status='published' AND publication_request IS NOT NULL
                ORDER BY memory_revision DESC LIMIT 1""",
                {"scope": digest(job["scope"]), "topic": job["topic"], "revision": job["memory_revision"]}).fetchone()
        old_ref = None
        if row:
            prior = self.universe.publication_receipt(row["operation_id"] + ":working-memory", scope=job["scope"])
            if prior:
                if prior["kind"] != "memory_working" or not any(
                        source.get("ref", {}).get("object_id") == ref["object_id"] for source in prior["sources"]):
                    raise UniverseConflict("file_conflict", "Prior working-memory receipt belongs to another topic")
                old_ref = prior["ref"]
            else:
                old_ref = (json.loads(row["publication_files"]) if row["publication_files"] else {}).get("working_memory", {}).get("ref")
        object_id = old_ref["object_id"] if old_ref else "dreaming-working-" + digest([job["scope"], job["topic"]])
        previous = self._latest(object_id, job["scope"], origin=old_ref["origin"] if old_ref else None)
        sources = [{"kind": "dreaming_publication", "ref": ref, "scope": job["scope"], "job_id": job["job_id"]}]
        if previous and previous["sources"] == sources:
            return previous
        return self.universe.publish(command_id=command,
            scope=job["scope"], kind="memory_working", title=job["topic"] + " - working memory.md",
            object_id=object_id, expected_version=previous["ref"]["version_id"] if previous else None,
            text=job["draft"]["working_memory"], media_type="text/markdown; charset=utf-8",
            sources=sources, metadata={"job_id": job["job_id"], "topic": job["topic"], "memory_revision": job["memory_revision"]})

    def _read(self, path):
        try:
            return self.gateway.read_text(path)
        except HarnessError as error:
            if error.status != 404:
                raise
            return None

    def _current(self, files, job, summary_ref, part, record, check):
        path = files.directory + "/" + _filename(record)
        owner = {"summary_object_id": summary_ref["object_id"], "part": part}
        text, source = self._read(path), self._read(path + ".source.json")
        content = job["draft"][part]
        desired = sha256(content.encode()).hexdigest()
        if desired != record["sha256"]:
            raise UniverseConflict("file_conflict", "Publication text does not match its retained version")
        existing = sha256(text.encode()).hexdigest() if text is not None else ""
        source_digest = sha256(source.encode()).hexdigest() if source is not None else None
        base = None
        retained_path = path
        if source is not None:
            try:
                saved = json.loads(source)
                if not isinstance(saved, dict):
                    raise ValueError("edited provenance")
                if saved.get("schema") is not None:
                    if saved["schema"] != "dreaming-current-file.v1" or saved["owner"] != owner:
                        raise ValueError("different file owner")
                elif set(saved) != {"path", "sha256", "size_bytes", "versions"}:
                    raise ValueError("edited provenance")
                retained_path = saved["path"]
                relocated = (retained_path.startswith(LEGACY_ROOT + "/")
                             and path == ROOT + retained_path[len(LEGACY_ROOT):]
                             and (files.root / retained_path).resolve() == (files.root / path).resolve())
                if (retained_path != path and not relocated) or not saved["versions"]:
                    raise ValueError("different file path")
                base = self.universe.read(saved["versions"][0]["ref"], scope=job["scope"], limit=1)["object"]
                owned = (base["ref"]["object_id"] == summary_ref["object_id"] if part == "summary" else
                    base["kind"] == "memory_working" and base["metadata"].get("topic") == job["topic"]
                    and any(s.get("ref", {}).get("object_id") == summary_ref["object_id"] for s in base["sources"]))
                if not owned or saved["sha256"] != base["sha256"] or saved["size_bytes"] != base["size_bytes"]:
                    raise ValueError("different file version")
                if saved.get("schema") and saved != {"schema": "dreaming-current-file.v1", "owner": owner,
                        "path": retained_path, "sha256": base["sha256"], "size_bytes": base["size_bytes"], "versions": [base]}:
                    raise ValueError("edited provenance")
            except (ValueError, KeyError, TypeError, UniverseNotFound) as error:
                raise UniverseConflict("file_conflict", "Current memory provenance was edited: " + path) from error
        if text is not None and existing not in {desired, base["sha256"] if base else None}:
            raise UniverseConflict("file_conflict", "Current memory was edited; it will not be overwritten: " + path)
        check()
        files.detach_current(retained_path, expected_sha256=base["sha256"] if base else desired,
                             expected_source_sha256=source_digest)
        body = json.dumps({"schema": "dreaming-current-file.v1", "owner": owner, "path": path,
                           "sha256": record["sha256"], "size_bytes": record["size_bytes"], "versions": [record]},
                          ensure_ascii=False, indent=2) + "\n"
        try:
            if existing != desired:
                check()
                self.gateway.write_text(path, content, expected_sha256=existing)
            if source != body:
                check()
                self.gateway.write_text(path + ".source.json", body, expected_sha256=source_digest or "")
        except HarnessError as error:
            if error.status != 409:
                raise
            raise UniverseConflict("file_conflict", "Current memory changed during publication: " + path) from error
        check()
        return {"ref": record["ref"], "path": path, "uri": "workspace:///" + quote(path, safe="/"),
                "source_path": path + ".source.json", "source_uri": "workspace:///" + quote(path + ".source.json", safe="/"),
                "sha256": record["sha256"], "size_bytes": record["size_bytes"]}
