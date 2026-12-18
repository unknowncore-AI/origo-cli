"""Incremental embeddings over retained versions, advanced by ResearchWorker.

One configuration belongs to a user workspace. Its source cursor feeds bounded
inference batches into exact-scope index partitions. No research Run or material
content is copied into this derived index, and queries never advance ingestion.
"""
from contextlib import contextmanager
from datetime import datetime, timezone
import json
from pathlib import Path
from time import time
from uuid import uuid4

from aros_protocol import KnowledgeEmbeddingConfiguration

from ..client import HarnessError
from ..database import local_path
from ._storage import atomic_json, encoded, identity, normalize_scope, operation_lock
from .client import UniverseConflict
from .embeddings import BATCH_SIZE, DEFAULT_MODEL, DEFAULT_MODEL_REVISION, EmbeddingError, OpenAICompatibleEngine, create_engine
from .semantic_index import SemanticIndex, is_collection
from .semantic_sources import read_window

SOURCE_PROJECTION = 3

def _now():
    return datetime.now(timezone.utc).isoformat()


def _owner(scope):
    return {key: value for key, value in normalize_scope(scope).items() if key != "project_id"}


def _retained_candidate(record):
    return record.get("kind") in {"collection_member", "representation_part"} or is_collection(record)


def _configuration(value):
    if value is None:
        return None
    if not isinstance(value, dict) or value.keys() - KnowledgeEmbeddingConfiguration.__annotations__.keys():
        raise ValueError("Use embedding configuration fields and a saved credential reference")
    value = dict(value)
    if value.get("provider") == "local":
        value.setdefault("model", DEFAULT_MODEL)
        value.setdefault("model_revision", DEFAULT_MODEL_REVISION)
        value.setdefault("threads", 2)
        if value["model"] != DEFAULT_MODEL:
            raise ValueError("Select the supported multilingual local embedding model")
        if value.get("dimensions", 384) != 384:
            raise ValueError("The local multilingual model uses 384 dimensions")
        if any(value.get(key) is not None for key in ("base_url", "credential_ref", "max_input_characters")):
            raise ValueError("Local embeddings use the installed tokenizer and do not use a service credential")
    elif value.get("provider") == "openai_compatible":
        # Validate transport and explicit limits without loading a model, making
        # a request, or fetching a secret during configuration.
        OpenAICompatibleEngine(value)
    else:
        raise ValueError("Choose local or openai_compatible embeddings")
    for name in ("threads", "dimensions", "max_input_characters"):
        if name in value and (type(value[name]) is not int or value[name] < 1):
            raise ValueError(name + " must be a positive integer")
    if value.get("threads", 1) > 8:
        raise ValueError("threads must be between 1 and 8")
    if value.get("credential_ref") and (not isinstance(value["credential_ref"], str)
                                       or not value["credential_ref"].startswith("secret:")):
        raise ValueError("Select a saved service credential")
    return value


def _config_key(scope, config):
    return identity([_owner(scope), {key: value for key, value in config.items() if key not in {"threads", "pricing"}}])


class KnowledgeSemantic:
    def __init__(self, knowledge, *, model_cache=None):
        self.knowledge, self.db = knowledge, knowledge.db
        self.root = local_path(knowledge.state_path).parent / "knowledge-index"
        self.model_cache = Path(model_cache) if model_cache else self.root / "models"
        self.index = SemanticIndex(knowledge, self.root / "vectors")

    def _config(self, scope):
        return self.db.execute("SELECT * FROM knowledge_embedding_configuration WHERE key=:key",
                               {"key": identity(_owner(scope))}).fetchone()

    def _row(self, key):
        return self.db.execute("SELECT * FROM knowledge_semantic_indexes WHERE key=:key", {"key": key}).fetchone()

    @contextmanager
    def _lock(self, key):
        with operation_lock(self.knowledge.state_path, self.root / "locks" / (key + ".lock"),
                            "knowledge-semantic", key) as check:
            yield check

    def configure(self, *, scope, configuration, command_id, expected_revision=None):
        scope, config = _owner(scope), _configuration(configuration)
        if not isinstance(command_id, str) or not command_id:
            raise ValueError("command_id is required")
        if expected_revision is not None and (type(expected_revision) is not int or expected_revision < 0):
            raise ValueError("expected_revision must be nonnegative")
        request = {"configuration": config, "expected_revision": expected_revision}
        command = identity([scope, command_id])
        with self.db.transaction(write=True, owner=("knowledge-embedding-config", identity(scope))):
            saved = self.db.execute("SELECT * FROM knowledge_embedding_commands WHERE key=:key", {"key": command}).fetchone()
            if saved:
                if saved["request_json"] != encoded(request):
                    raise UniverseConflict("conflict", "The embedding configuration command already has a different request")
                result = json.loads(saved["result_json"])
            else:
                result = self._save_configuration(scope, config, command, request, expected_revision)
        # The command fixes the configuration revision; derived progress remains
        # current, including when a previously prepared configuration is reused.
        return self._status(scope, result["configuration"], result["revision"])

    def _save_configuration(self, scope, config, command, request, expected_revision):
        previous = self._config(scope)
        revision = previous["revision"] if previous else 0
        if expected_revision is not None and expected_revision != revision:
            raise UniverseConflict("conflict", "Embedding configuration has changed")
        self.db.execute("""INSERT INTO knowledge_embedding_configuration(key,scope_json,revision,configuration_json,updated_at)
            VALUES(:key,:scope,:revision,:config,:now) ON CONFLICT(key) DO UPDATE SET
            revision=excluded.revision,configuration_json=excluded.configuration_json,updated_at=excluded.updated_at""",
            {"key": identity(scope), "scope": encoded(scope), "revision": revision + 1, "config": encoded(config), "now": _now()})
        if config:
            key = _config_key(scope, config)
            root = self._row(key)
            error = json.loads(root["error_json"]) if root and root["error_json"] else None
            if error and error.get("command_id") and error.get("attempt_id"):
                # A new human configuration command authorizes one explicit
                # retry of this retained failure, including after a key repair.
                # Command replay never reaches this write or renews the intent.
                error["explicit_retry_revision"] = revision + 1
                error.pop("retry_after", None)
            else:
                error = None
            self.db.execute("UPDATE knowledge_semantic_indexes SET error_json=:error WHERE key=:key",
                            {"key": key, "error": encoded(error) if error else None})
        result = {"scope": scope, "revision": revision + 1, "configuration": config}
        self.db.execute("INSERT INTO knowledge_embedding_commands(key,request_json,result_json) VALUES(:key,:request,:result)",
            {"key": command, "request": encoded(request), "result": encoded(result)})
        return result

    def get(self, scope, *, include_pending_count=True):
        scope = normalize_scope(scope)
        saved = self._config(scope)
        config = json.loads(saved["configuration_json"]) if saved else None
        return self._status(scope, config, saved["revision"] if saved else 0,
                            include_pending_count=include_pending_count)

    def _status(self, scope, config, revision, *, include_pending_count=True):
        result = {"scope": scope, "revision": revision,
                  "configuration": config, "configured": config is not None,
                  "status": "disabled", "indexed": 0, "pending": 0}
        if config is None:
            return result
        key = _config_key(scope, config)
        root = self._row(key)
        model = json.loads(root["configuration_json"]).get("identity") if root else None
        if model:
            result["indexed"] = sum(row["count"] for row in self._shards(key, model, scope))
        after = root["source_cursor"] if root else 0
        changes = self.knowledge.universe.changes(scope=scope, after=after, limit=1,
                                                 searchable_only=True, include_count=include_pending_count, include_structured=True)
        result["pending"] = changes.get("remaining")
        if root and root["error_json"]:
            error = json.loads(root["error_json"])
            result.update(status="error", error={"code": error["code"], "message": error["message"]})
        else:
            result["status"] = "pending" if (not model or changes["items"] or root["working_json"]
                                              or json.loads(root["configuration_json"]).get("source_projection") != SOURCE_PROJECTION
                                              or self.index.needs_refresh(key)) else "ready"
        return result

    def _shards(self, key, model, scope):
        from ._storage import scope_filter
        where, values = scope_filter(self.db.dialect, "i.scope_json", scope, exact_scope=self.knowledge.exact_scope)
        rows = self.db.execute(f"""SELECT COALESCE(s.current_count,s.count) AS count,i.configuration_json FROM knowledge_semantic_shards s
            JOIN knowledge_semantic_indexes i ON i.key=s.index_key
            WHERE i.owner_key=:key AND {where}""", {**values, "key": key}).fetchall()
        return [row for row in rows if json.loads(row["configuration_json"])["identity"] == model]

    def pending(self, *, rows=None):
        # One identity per configured workspace, regardless of its file count.
        if rows is None:
            rows = self.db.execute("SELECT scope_json,configuration_json FROM knowledge_embedding_configuration ORDER BY key")
        for row in rows:
            scope, config = json.loads(row["scope_json"]), json.loads(row["configuration_json"])
            if config is None:
                continue
            root = self._row(_config_key(scope, config))
            if root and json.loads(root["configuration_json"]).get("source_projection") != SOURCE_PROJECTION:
                yield {"scope": scope}
                continue
            error = json.loads(root["error_json"]) if root and root["error_json"] else None
            if error and not error.get("explicit_retry_revision"):
                if error["code"] == "budget_exhausted":
                    from .user_config import UserKnowledgeConfig
                    group = UserKnowledgeConfig(self.knowledge)._group(_owner(scope))
                    if group is None or (group["revision"] == error.get("budget_revision")
                            and group.get("max_total_tokens") is not None
                            and group["usage"]["known_total_tokens"] >= group["max_total_tokens"]):
                        continue
                elif error.get("retry_after", float("inf")) > time():
                    continue
            if (root is None or root["working_json"] or not json.loads(root["configuration_json"]).get("identity")
                    or self.index.needs_refresh(_config_key(scope, config))):
                yield {"scope": scope}
            elif self.knowledge.universe.changes(scope=scope, after=root["source_cursor"], limit=1,
                                                 searchable_only=True, include_count=False, include_structured=True)["items"]:
                yield {"scope": scope}

    def _engine(self, config):
        return create_engine(config, self.model_cache, gateway=self.knowledge.gateway)

    def _embed(self, engine, texts, scope, *, operation_id, sources, query=False, retry=None):
        if not isinstance(engine, OpenAICompatibleEngine):
            return engine.embed(texts, query=query)
        if self.knowledge.gateway is None:
            raise EmbeddingError("gateway_missing", "Remote embeddings require the connected Harness")
        from .user_config import UserKnowledgeConfig
        try:
            group_id = UserKnowledgeConfig(self.knowledge).ensure_allowance(scope)
        except HarnessError as error:
            raise EmbeddingError(error.error.get("code", "harness_error"), str(error),
                                 retryable=error.error.get("retryable") is True) from None
        except OSError:
            raise EmbeddingError("transport", "Knowledge allowance connection failed", retryable=True) from None
        try:
            return engine.embed(texts, query=query, scope=scope, operation_id=operation_id,
                budget_group_id=group_id, sources=sources, retry=retry, retry_once=query)
        except EmbeddingError as error:
            if error.code == "budget_exhausted" and not query:
                group = UserKnowledgeConfig(self.knowledge)._group(_owner(scope))
                error.receipt["budget_revision"] = group["revision"] if group else None
            raise

    def _initialize(self, key, scope, config):
        self.db.execute("""INSERT INTO knowledge_semantic_indexes(key,owner_key,scope_json,configuration_json,updated_at)
            VALUES(:key,:key,:scope,:config,:now) ON CONFLICT(key) DO NOTHING""",
            {"key": key, "scope": encoded(scope), "config": encoded({"configuration": config, "identity": None}), "now": _now()})

    def advance(self, scope):
        """At most 32 fragments and one page of 20 catalog changes per call."""
        scope = _owner(scope)
        saved = self._config(scope)
        config = json.loads(saved["configuration_json"]) if saved else None
        if config is None:
            return
        key = _config_key(scope, config)
        with self._lock(key) as check:
            self._initialize(key, scope, config)
            try:
                root = self._row(key)
                working = json.loads(root["working_json"]) if root["working_json"] else None
                if working and "prepared_batch" in working:
                    # Preserve already completed inference before an upgrade
                    # resets the source projection's continuation position.
                    self._install_batch(key, working["prepared_batch"], check)
                    return
                scanning = (working and is_collection(working.get("object", {}))
                            and not working.get("members_refreshed"))
                # Finish the bounded parent pages before rebuilding each marked
                # shard once; a large manifest must not rebuild it per page.
                if not scanning and self.index.refresh(key, scope):
                    return
                engine = self._engine(config)
                root = self._row(key)
                info = json.loads(root["configuration_json"])
                if info.get("identity") != engine.identity or info.get("source_projection") != SOURCE_PROJECTION:
                    info["identity"] = engine.identity
                    info["runtime"] = getattr(engine, "runtime", None)
                    info["source_projection"] = SOURCE_PROJECTION
                    self.db.execute("""UPDATE knowledge_semantic_indexes SET configuration_json=:config,
                        source_cursor=0,working_json=NULL,error_json=NULL WHERE key=:key""",
                        {"key": key, "config": encoded(info)})
                    root = self._row(key)
                elif info.get("runtime") != getattr(engine, "runtime", None):
                    info["runtime"] = getattr(engine, "runtime", None)
                    self.db.execute("UPDATE knowledge_semantic_indexes SET configuration_json=:config WHERE key=:key",
                                    {"key": key, "config": encoded(info)})
                self._advance_sources(root, scope, engine, check)
            except EmbeddingError as error:
                failure = {"code": error.code, "message": str(error), "retryable": error.retryable, **error.receipt}
                if error.retryable and error.code != "budget_exhausted":
                    failure["retry_after"] = time() + 60
                self.db.execute("UPDATE knowledge_semantic_indexes SET error_json=:error,updated_at=:now WHERE key=:key",
                    {"key": key, "error": encoded(failure), "now": _now()})

    def _advance_sources(self, root, scope, engine, check):
        key, cursor = root["key"], root["source_cursor"]
        working = json.loads(root["working_json"]) if root["working_json"] else None
        if working and "prepared_batch" in working:
            return self._install_batch(key, working["prepared_batch"], check)
        if working and is_collection(working.get("object", {})) and not working.get("members_refreshed"):
            self._advance_collection(key, scope, cursor, working)
            return
        if (working and not _retained_candidate(working["object"])
                and not self.knowledge.universe.select([working["object"]["ref"]], scope=scope,
                    library_filter={"state": "all"})["items"]):
            cursor, working = working["cursor"], None
        page = self.knowledge.universe.changes(scope=scope, after=working["cursor"] if working else cursor,
                                               limit=20, searchable_only=True, include_count=False, include_structured=True)
        remaining = iter(page["items"])
        fragments, texts = [], []
        # A batch can span several small sources. A large source is resumed at
        # its exact UTF-8/character offsets after the last embedded fragment.
        partitions, memberships = {}, {}
        while len(fragments) < BATCH_SIZE:
            if working is None:
                item = next(remaining, None)
                if item is None:
                    cursor = page["next_after"]
                    break
                record = item["object"]
                if not record.get("category") and record["kind"] not in {"representation_part", "collection_member"}:
                    cursor = item["cursor"]
                    continue
                # A content-addressed member can precede its parent manifest.
                # Retain its vectors; Native selection owns when it is visible.
                if (not _retained_candidate(record)
                        and not self.knowledge.universe.select([record["ref"]], scope=scope,
                            library_filter={"state": "all"})["items"]):
                    cursor = item["cursor"]
                    continue
                self.index.invalidate(key, record["ref"])
                if is_collection(record):
                    # Retire any body fragments retained by an older projection.
                    self.index.invalidate_members(key, [record["ref"]])
                working = {"cursor": item["cursor"], "object": record, "byte_offset": 0, "char_offset": 0}
            record = working["object"]
            if is_collection(record) and not working.get("members_refreshed"):
                if fragments:
                    break
                self._advance_collection(key, scope, cursor, working)
                return
            if is_collection(record):
                working["field"] = "title"
            window = read_window(self.knowledge.universe, record, working, scope)
            field, text = window["field"], window["text"]
            start = working["char_offset"]
            end = 0
            for part in engine.fragments(text):
                end = part["end"]
                if part["text"].strip():
                    source = record.get("metadata", {}).get("material_ref", record["ref"])
                    fragment = {"ref": record["ref"], "object_ref": source,
                                "start": start + part["start"], "end": start + end, "field": field,
                                "byte_start": working["byte_offset"] + len(text[:part["start"]].encode("utf-8")),
                                "byte_end": working["byte_offset"] + len(text[:end].encode("utf-8"))}
                    fragments.append(fragment)
                    texts.append(part["text"])
                    partitions[len(fragments) - 1] = record["scope"]
                    memberships[len(fragments) - 1] = _retained_candidate(record)
                if len(fragments) == BATCH_SIZE:
                    break
            if end == len(text) and window["field_complete"]:
                if window["next_field"] is None:
                    cursor, working = working["cursor"], None
                else:
                    working.update(field_ordinal=window["next_field"], char_offset=0, byte_offset=0)
            else:
                working["char_offset"] += end
                working["byte_offset"] += window["consumed_bytes"] if end == len(text) else len(text[:end].encode("utf-8"))
            if working is not None:
                break
        # Projection upgrades replay the existing cursor, not paid inference.
        # Fragment identity already includes model, exact source and ranges.
        fragment_keys = [identity([identity([key, partitions[i], engine.identity]), fragment])
                         for i, fragment in enumerate(fragments)]
        stored = self.index.stored(fragment_keys)
        missing = [i for i, fragment_key in enumerate(fragment_keys) if fragment_key not in stored]
        vectors = self._embed(engine, [texts[i] for i in missing], scope, operation_id="knowledge-index:" + key,
            sources=[{**fragments[i], "scope": partitions[i]} for i in missing],
            retry=json.loads(root["error_json"]) if root["error_json"] else None) if missing else []
        check()
        grouped = {}
        for i, vector in zip(missing, vectors):
            fragment = fragments[i]
            partition = partitions[i]
            part_key = identity([key, partition, engine.identity])
            grouped.setdefault(part_key, {"scope": partition, "fragments": [], "vectors": []})
            grouped[part_key]["fragments"].append(fragment)
            grouped[part_key]["vectors"].append(vector)
            if memberships[i]:
                grouped[part_key]["refresh_current"] = True
        if not grouped:
            self._finish(key, cursor, working)
            return
        name = uuid4().hex + ".json"
        path = self.root / "batches" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        atomic_json(path, {"groups": grouped, "identity": engine.identity, "cursor": cursor, "working": working})
        self.db.execute("UPDATE knowledge_semantic_indexes SET working_json=:working WHERE key=:key",
                        {"key": key, "working": encoded({"prepared_batch": name})})
        self._install_batch(key, name, check)

    def _advance_collection(self, key, scope, cursor, working):
        """Page only this parent and its exact predecessor, at a frozen cut."""
        position = working.setdefault("collection_members", {"previous_version": False, "cursor": None, "through": None})
        page = self.knowledge.universe.request({"op": "collection_members", "ref": working["object"]["ref"],
            "scope": scope, "exact_scope": self.knowledge.exact_scope, "limit": 100, **position})
        self.index.invalidate_members(key, [item["ref"] for item in page["items"]])
        position["through"], position["cursor"] = page["source_cut"], page["next_cursor"]
        if position["cursor"] is None:
            if position["previous_version"]:
                working.pop("collection_members")
                working["members_refreshed"] = True
            else:
                position["previous_version"] = True
        self._finish(key, cursor, working)

    def _finish(self, key, cursor, working):
        self.db.execute("""UPDATE knowledge_semantic_indexes SET source_cursor=:cursor,working_json=:working,
            error_json=NULL,updated_at=:now WHERE key=:key""",
            {"key": key, "cursor": cursor, "working": encoded(working) if working else None, "now": _now()})

    def _install_batch(self, key, name, check):
        path = self.root / "batches" / name
        batch = json.loads(path.read_text(encoding="utf-8"))
        grouped = batch["groups"]
        # An interrupted publication reuses saved vectors and exact fragment
        # keys. Inference is not repeated for already completed partitions.
        for part_key, group in grouped.items():
            self.db.execute("""INSERT INTO knowledge_semantic_indexes(key,owner_key,scope_json,configuration_json,updated_at)
                VALUES(:key,:owner,:scope,:config,:now) ON CONFLICT(key) DO NOTHING""",
                {"key": part_key, "owner": key, "scope": encoded(group["scope"]),
                 "config": encoded({"identity": batch["identity"]}), "now": _now()})
            check()
            self.index.add(part_key, group["fragments"], group["vectors"], finish=lambda: None,
                           refresh_current=group.get("refresh_current", False))
        with self.db.transaction(write=True, owner=("knowledge-semantic", key)):
            self._finish(key, batch["cursor"], batch["working"])
        path.unlink(missing_ok=True)

    def search(self, query, scope, *, count=300, include_history=False, kind=None, category=None, through=None,
               library_filter=None, select=None):
        scope = normalize_scope(scope)
        saved = self._config(scope)
        config = json.loads(saved["configuration_json"]) if saved else None
        if config is None:
            return []
        key = _config_key(scope, config)
        root = self._row(key)
        model = json.loads(root["configuration_json"]).get("identity") if root else None
        if model is None:
            return []
        engine = self._engine(config)
        if engine.identity != model:
            raise EmbeddingError("model_changed", "The embedding model changed; incremental indexing must prepare its current revision")
        fragments = list(engine.fragments(query, query=True))
        # Reuse queries within one configured revision, independent of the cut
        # and filters. Explicit reconfiguration permits a new attempt after a
        # provider/key repair without rebuilding existing source vectors.
        vectors = self._embed(engine, [part["text"] for part in fragments], scope, query=True,
            operation_id="knowledge-query:" + identity([scope, saved["revision"], engine.identity, query]),
            sources=[{"start": part["start"], "end": part["end"]} for part in fragments]) if fragments else []
        if not vectors:
            return []
        # Long questions contribute all their fragments to one query vector.
        vector = [sum(values) / len(vectors) for values in zip(*vectors)]
        return self.index.search(key, model, scope, vector, count=count, include_history=include_history,
                                 kind=kind, category=category, through=through, library_filter=library_filter, select=select)
