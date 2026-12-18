"""Bounded vector shards; Universe remains the authority for content and access.

Each update writes a new file before committing its manifest and fragment IDs.
Current retrieval shares the historical file until a revision requires a
filtered view. Both remain immutable while mapped by readers.
"""
import json
import os
from pathlib import Path
from uuid import uuid4

from ._storage import encoded, identity, operation_lock, scope_filter
from .embeddings import EmbeddingError

SHARD_SIZE = 16_384


def is_collection(record):
    return record.get("kind") == "material" and isinstance(record.get("metadata", {}).get("collection"), dict)


def source_key(ref):
    return encoded([ref["origin"], ref["object_id"]])


def _native():
    try:
        # USearch promotes NumKong's native symbols to RTLD_GLOBAL on POSIX.
        # Initialize ORT first: importing its bindings afterwards crashes with
        # the supported ORT/NumKong wheels, including remote-to-local switches.
        import onnxruntime  # noqa: F401
        import numpy as np
        from usearch.index import Index
        return np, Index
    except ImportError:
        raise EmbeddingError("dependency", "Semantic indexing requires the knowledge-semantic package extra") from None


class SemanticIndex:
    def __init__(self, knowledge, root):
        self.knowledge, self.db, self.root = knowledge, knowledge.db, Path(root)

    def _generation_lock(self, key):
        return operation_lock(self.knowledge.state_path, self.root / "locks" / (key + ".lock"),
                              "knowledge-vector-files", key)

    def _save(self, index, key, ordinal, *, current=False):
        relative = Path(key) / f"{ordinal}-{'current-' if current else ''}{uuid4().hex}.usearch"
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        index.save(str(path))
        with path.open("rb") as stream:
            os.fsync(stream.fileno())
        return relative.as_posix()

    def _collect(self, key, ordinal):
        # Readers pin an immutable mapping under this short lock. Background
        # model calls and source scanning never hold the file-generation lock.
        with self._generation_lock(key):
            row = self.db.execute("SELECT path,current_path FROM knowledge_semantic_shards WHERE index_key=:key AND ordinal=:ordinal",
                                  {"key": key, "ordinal": ordinal}).fetchone()
            retained = {row["path"], row["current_path"]}
            for path in (self.root / key).glob(f"{ordinal}-*.usearch"):
                if path.relative_to(self.root).as_posix() not in retained:
                    try:
                        path.unlink(missing_ok=True)
                    except PermissionError:
                        # A Windows reader may still hold a previous generation.
                        pass

    def _view(self, key, ordinal, *, include_history, through):
        _, Index = _native()
        with self._generation_lock(key):
            # Reload the committed path while cleanup cannot remove it; the
            # earlier shard listing may precede a completed generation change.
            row = self.db.execute("SELECT * FROM knowledge_semantic_shards WHERE index_key=:key AND ordinal=:ordinal",
                                  {"key": key, "ordinal": ordinal}).fetchone()
            current = (not include_history and row["current_path"] and not row["needs_refresh"]
                       and row["current_cut"] is not None
                       and (through is None or through >= row["current_cut"]))
            index = Index(ndim=row["dimensions"], metric="cos", dtype="f32")
            index.view(str(self.root / (row["current_path"] if current else row["path"])))
        return index

    def needs_refresh(self, owner):
        return self.db.execute("""SELECT 1 FROM knowledge_semantic_shards s
            JOIN knowledge_semantic_indexes i ON i.key=s.index_key
            WHERE i.owner_key=:owner AND s.needs_refresh=1 LIMIT 1""", {"owner": owner}).fetchone() is not None

    def stored(self, keys):
        """Find already published fragments without loading their vectors."""
        values = {"k" + str(i): key for i, key in enumerate(keys)}
        if not values:
            return set()
        placeholders = ",".join(":" + name for name in values)
        return {row["key"] for row in self.db.execute(
            f"SELECT key FROM knowledge_semantic_fragments WHERE key IN ({placeholders})", values).fetchall()}

    def invalidate(self, owner, ref):
        """Only shards containing another version of this source are affected."""
        self.db.execute("""UPDATE knowledge_semantic_shards SET needs_refresh=1 WHERE
            EXISTS (SELECT 1 FROM knowledge_semantic_indexes i WHERE i.key=index_key AND i.owner_key=:owner)
            AND EXISTS (SELECT 1 FROM knowledge_semantic_fragments f
                WHERE f.index_key=knowledge_semantic_shards.index_key AND f.shard=knowledge_semantic_shards.ordinal
                AND ((f.source_key=:source AND f.ref_json<>:ref) OR (f.object_key=:source AND f.object_ref_json<>:ref)))""",
            {"owner": owner, "source": source_key(ref), "ref": encoded(ref)})

    def invalidate_members(self, owner, refs):
        """A parent revision changes eligibility without revising its members."""
        refs = {encoded(ref): ref for ref in refs}
        if not refs:
            return
        values = {"owner": owner}
        for i, (reference, ref) in enumerate(refs.items()):
            values["r" + str(i)], values["s" + str(i)] = reference, source_key(ref)
        exact = ",".join(":r" + str(i) for i in range(len(refs)))
        sources = ",".join(":s" + str(i) for i in range(len(refs)))
        self.db.execute(f"""UPDATE knowledge_semantic_shards SET needs_refresh=1 WHERE (index_key,ordinal) IN (
            SELECT f.index_key,f.shard FROM knowledge_semantic_fragments f
            JOIN knowledge_semantic_indexes i ON i.key=f.index_key WHERE i.owner_key=:owner
            AND (f.source_key IN ({sources}) OR f.object_key IN ({sources}))
            AND (f.ref_json IN ({exact}) OR f.object_ref_json IN ({exact})))""", values)

    def refresh(self, owner, scope):
        """Refresh at most one bounded shard, reusing its recorded vectors."""
        shard = self.db.execute("""SELECT s.* FROM knowledge_semantic_shards s
            JOIN knowledge_semantic_indexes i ON i.key=s.index_key
            WHERE i.owner_key=:owner AND s.needs_refresh=1 ORDER BY i.key,s.ordinal LIMIT 1""", {"owner": owner}).fetchone()
        if shard is None:
            return False
        key, ordinal = shard["index_key"], shard["ordinal"]
        rows = self.db.execute("SELECT id,ref_json,field FROM knowledge_semantic_fragments WHERE index_key=:key AND shard=:ordinal",
                               {"key": key, "ordinal": ordinal}).fetchall()
        refs = list({row["ref_json"]: json.loads(row["ref_json"]) for row in rows}.values())
        accepted, collections, cut = set(), set(), None
        for start in range(0, len(refs), 100):
            # Library organization is a query-time choice; restoring an object
            # must not require embedding its unchanged content again.
            page = self.knowledge.universe.select(refs[start:start + 100], scope=scope, through=cut,
                                                 library_filter={"state": "all"})
            cut = page["source_cut"]
            accepted.update(encoded(item["ref"]) for item in page["items"])
            collections.update(encoded(item["ref"]) for item in page["items"] if is_collection(item))
        rejected = [row["id"] for row in rows if row["ref_json"] not in accepted
                    or (row["ref_json"] in collections and row["field"] != "title")]
        _, Index = _native()
        index = Index(ndim=shard["dimensions"], metric="cos", dtype="f32")
        # Parent publication can make a previously hidden member eligible again.
        # Rebuild from the complete immutable vectors, not the filtered view.
        index.load(str(self.root / shard["path"]))
        if rejected:
            index.remove(rejected, threads=1)
        path = self._save(index, key, ordinal, current=True) if rejected else None
        with self.db.transaction(write=True, owner=("knowledge-semantic", key)):
            self.db.execute("""UPDATE knowledge_semantic_shards SET current_path=:path,
                current_count=:count,current_cut=:cut,needs_refresh=0 WHERE index_key=:key AND ordinal=:ordinal""",
                {"path": path, "count": len(index), "cut": cut, "key": key, "ordinal": ordinal})
        del index
        self._collect(key, ordinal)
        return True

    def add(self, key, fragments, vectors, *, finish, refresh_current=False):
        """Commit one inference batch and its source cursor together.

        The caller owns the per-configuration operation lock. A crash before
        the SQL commit leaves an unreferenced file, never a visible half-index.
        """
        if not fragments:
            with self.db.transaction(write=True, owner=("knowledge-semantic", key)):
                finish()
            return
        np, Index = _native()
        dimensions = len(vectors[0])
        written = []
        with self.db.transaction(write=True, owner=("knowledge-semantic", key)):
            position = 0
            while position < len(fragments):
                tail = self.db.execute("""SELECT * FROM knowledge_semantic_shards WHERE index_key=:key
                    ORDER BY ordinal DESC LIMIT 1""", {"key": key}).fetchone()
                ordinal = tail["ordinal"] if tail and tail["count"] < SHARD_SIZE else (tail["ordinal"] + 1 if tail else 0)
                index = Index(ndim=dimensions, metric="cos", dtype="f32")
                current = None
                if tail and ordinal == tail["ordinal"]:
                    if tail["dimensions"] != dimensions:
                        raise EmbeddingError("dimensions_changed", "Embedding dimensions changed; select a new model revision before rebuilding")
                    index.load(str(self.root / tail["path"]))
                    if tail["current_path"]:
                        current = Index(ndim=dimensions, metric="cos", dtype="f32")
                        current.load(str(self.root / tail["current_path"]))
                end = min(len(fragments), position + SHARD_SIZE - len(index))
                ids, batch = [], []
                for fragment, vector in zip(fragments[position:end], vectors[position:end]):
                    fragment_key = identity([key, fragment])
                    row = self.db.execute("""INSERT INTO knowledge_semantic_fragments
                        (key,index_key,shard,ref_json,object_ref_json,source_key,object_key,start,"end",field,byte_start,byte_end)
                        VALUES(:key,:index,:shard,:ref,:object,:source_key,:object_key,:start,:end,:field,:byte_start,:byte_end)
                        ON CONFLICT(key) DO NOTHING RETURNING id""", {
                        "key": fragment_key, "index": key, "shard": ordinal,
                        "ref": encoded(fragment["ref"]), "object": encoded(fragment["object_ref"]),
                        "source_key": source_key(fragment["ref"]), "object_key": source_key(fragment["object_ref"]),
                        "start": fragment["start"], "end": fragment["end"], "field": fragment["field"],
                        "byte_start": fragment["byte_start"], "byte_end": fragment["byte_end"]}).fetchone()
                    if row:
                        ids.append(row["id"])
                        batch.append(vector)
                if ids:
                    index.add(np.asarray(ids, dtype=np.uint64), np.asarray(batch, dtype=np.float32), threads=1)
                    path = self._save(index, key, ordinal)
                    current_path = None
                    if current is not None:
                        current.add(np.asarray(ids, dtype=np.uint64), np.asarray(batch, dtype=np.float32), threads=1)
                        current_path = self._save(current, key, ordinal, current=True)
                    self.db.execute("""INSERT INTO knowledge_semantic_shards(index_key,ordinal,path,count,dimensions,current_path,current_count)
                        VALUES(:key,:ordinal,:path,:count,:dimensions,:current,:current_count) ON CONFLICT(index_key,ordinal)
                        DO UPDATE SET path=excluded.path,count=excluded.count,dimensions=excluded.dimensions,
                        current_path=excluded.current_path,current_count=excluded.current_count""",
                        {"key": key, "ordinal": ordinal, "path": path, "count": len(index), "dimensions": dimensions,
                         "current": current_path, "current_count": len(current) if current is not None else len(index)})
                    if refresh_current:
                        self.db.execute("""UPDATE knowledge_semantic_shards SET needs_refresh=1
                            WHERE index_key=:key AND ordinal=:ordinal""", {"key": key, "ordinal": ordinal})
                    written.append(ordinal)
                del current, index
                position = end
            finish()
        for ordinal in written:
            self._collect(key, ordinal)

    def shards(self, owner_key, model_identity, scope):
        where, params = scope_filter(self.db.dialect, "i.scope_json", scope,
                                    exact_scope=self.knowledge.exact_scope)
        rows = self.db.execute(f"""SELECT s.index_key,s.ordinal,s.dimensions,i.configuration_json FROM knowledge_semantic_shards s
            JOIN knowledge_semantic_indexes i ON i.key=s.index_key
            WHERE i.owner_key=:owner AND {where} ORDER BY i.key,s.ordinal""", {**params, "owner": owner_key}).fetchall()
        return [row for row in rows if json.loads(row["configuration_json"])["identity"] == model_identity]

    def search(self, owner_key, model_identity, scope, vector, *, count=300, include_history=False,
               kind=None, category=None, through=None, library_filter=None, select=None):
        """Search only visible partitions, then return exact fragment references."""
        np, _ = _native()
        select = select or self.knowledge.universe.select
        rows = self.shards(owner_key, model_identity, scope)
        matches, eligible, readable, collections = {}, {}, {}, set()
        cut = through
        for row in rows:
            if row["dimensions"] != len(vector):
                raise EmbeddingError("dimensions_changed", "Query embeddings do not match the retained index dimensions")
            index = self._view(row["index_key"], row["ordinal"], include_history=include_history, through=cut)
            # Many passages from one long original count as one candidate.
            # Expand within the bounded shard until enough distinct originals
            # have been considered, instead of letting that document fill k.
            requested, loaded, candidates = min(count, len(index)), {}, {}
            while requested:
                nearest = index.search(np.asarray(vector, dtype=np.float32), count=requested,
                                       exact=requested == len(index), threads=1)
                missing = [int(match.key) for match in nearest if int(match.key) not in loaded]
                for start in range(0, len(missing), 200):
                    parameters = {"i" + str(i): value for i, value in enumerate(missing[start:start + 200])}
                    placeholders = ",".join(":" + key for key in parameters)
                    found = self.db.execute(f"SELECT * FROM knowledge_semantic_fragments WHERE id IN ({placeholders})", parameters).fetchall()
                    loaded.update((item["id"], item) for item in found)
                # Derived current files can lag a just-published parent. Count
                # only eligible originals toward k, including unfiltered reads.
                unknown = list({item["object_ref_json"] for item in loaded.values()} - eligible.keys())
                for start in range(0, len(unknown), 100):
                    keys = unknown[start:start + 100]
                    selected = select([json.loads(key) for key in keys],
                        scope=scope, through=cut, include_history=include_history, kind=kind, category=category,
                        library_filter=library_filter)
                    cut = selected["source_cut"]
                    valid = {encoded(item["ref"]) for item in selected["items"]}
                    collections.update(encoded(item["ref"]) for item in selected["items"] if is_collection(item))
                    eligible.update((key, key in valid) for key in keys)
                # Parsed candidates also have an exact representation version;
                # its visibility can differ from that of the original member.
                unknown = list({item["ref_json"] for item in loaded.values()
                                if item["ref_json"] != item["object_ref_json"]} - readable.keys())
                for start in range(0, len(unknown), 100):
                    keys = unknown[start:start + 100]
                    selected = select([json.loads(key) for key in keys],
                        scope=scope, through=cut, include_history=include_history, library_filter={"state": "all"})
                    cut = selected["source_cut"]
                    valid = {encoded(item["ref"]) for item in selected["items"]}
                    readable.update((key, key in valid) for key in keys)
                for match in nearest:
                    item = loaded[int(match.key)]
                    if eligible.get(item["object_ref_json"]) is False or readable.get(item["ref_json"]) is False:
                        continue
                    if item["object_ref_json"] in collections and item["field"] != "title":
                        # Old projections may still retain manifest JSON vectors.
                        # They are never research passages or ranking candidates.
                        continue
                    candidate = (float(match.distance), item)
                    previous = candidates.get(item["object_ref_json"])
                    if previous is None or candidate[0] < previous[0]:
                        candidates[item["object_ref_json"]] = candidate
                if len(candidates) >= count or requested == len(index):
                    break
                requested = min(len(index), requested * 2)
            for key, candidate in candidates.items():
                if key not in matches or candidate[0] < matches[key][0]:
                    matches[key] = candidate
            del index
            if len(matches) > count:
                matches = dict(sorted(matches.items(), key=lambda item: item[1][0])[:count])
        return [{"ref": json.loads(item["ref_json"]), "object_ref": json.loads(item["object_ref_json"]),
                 "start": item["start"], "end": item["end"], "field": item["field"],
                 "byte_start": item["byte_start"], "byte_end": item["byte_end"], "distance": distance}
                for distance, item in sorted(matches.values(), key=lambda item: item[0])[:count]]
