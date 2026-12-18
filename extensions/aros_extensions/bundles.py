"""Release-owned complete packages; installation still belongs to ExtensionStore."""
from __future__ import annotations

from contextlib import contextmanager
import json
from pathlib import Path
import shutil
import tempfile
from typing import Any

from .packages import ExtensionStore, PackageConflict, PackageError, _content_manifest


_ROOT = Path(__file__).parent / "bundled"


def bundled_catalog(store: ExtensionStore | None = None) -> dict[str, Any]:
    """List shipped choices, not installed dependencies or active connectors."""
    manifest = _manifest()
    items = [
        {**{key: value for key, value in item.items() if key not in {"source", "aliases"}},
         "default": bool(item.get("default"))}
        for item in manifest["items"]]
    if store is not None:
        installed = {(row["kind"], row["name"]): json.loads(row["receipt"])
                     for row in store.db.execute("SELECT kind,name,receipt FROM installed")}
        for item, source in zip(items, manifest["items"]):
            receipt = next((installed[(item["kind"], name)]
                            for name in [item["name"], *source.get("aliases", [])]
                            if (item["kind"], name) in installed), None)
            item["installed"] = store._view(receipt, None) if receipt else None
    return {"format": manifest["format"], "items": items}


def _manifest():
    return json.loads((_ROOT / "catalog.json").read_text(encoding="utf-8"))


@contextmanager
def _bundle_source(item: dict[str, Any], name: str):
    # pip may compile Python data scripts on installation. These interpreter-local
    # caches are not release assets and can contain the product venv's old path.
    with tempfile.TemporaryDirectory(prefix="aros-bundle-") as temporary:
        source = Path(temporary) / name
        shutil.copytree(_ROOT / item["source"], source,
                        ignore=shutil.ignore_patterns("__pycache__", "*.pyc", "*.pyo"))
        yield source


def install_bundle(store: ExtensionStore, bundle_id: str, *, operation_id: str,
                   expected_revision: str | None = None) -> dict[str, Any]:
    prior = store.db.execute("SELECT request FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
    if prior:
        request = json.loads(prior["request"])
        source = request.get("source", "")
        if (not source.startswith("bundled:") or source.removeprefix("bundled:").rsplit("@", 1)[0] != bundle_id
                or request.get("expected_revision") != expected_revision):
            raise PackageConflict("operation_id belongs to another installation")
        return store._finish(operation_id)
    selected = next((item for item in _manifest()["items"]
                     if item["bundle_id"] == bundle_id or bundle_id in item.get("aliases", [])), None)
    if selected is None:
        raise PackageError("unknown bundled package")
    name = selected["name"]
    source_identity = f"bundled:{bundle_id}@{selected['version']}"
    if bundle_id in selected.get("aliases", []) and store.current(selected["kind"], bundle_id):
        name = bundle_id
    # Materialize the shipped tree, then use the one normal versioned installer.
    with _bundle_source(selected, name) as source:
        return store.install(source, kind=selected["kind"], name=name,
                             operation_id=operation_id, expected_revision=expected_revision,
                             source_identity=source_identity)


def _installation(store, kind, name, revision):
    operation = store.installation_operation({"kind": kind, "name": name, "revision": revision})
    return (operation["operation_id"], operation["request"]) if operation else (None, None)


def _activation_lineage(store, receipt, bundle_ids):
    revisions, default = [], False
    revision = receipt["revision"]
    while revision:
        operation_id, request = _installation(store, receipt["kind"], receipt["name"], revision)
        if request is None:
            break
        source = request["source"]
        identity = source.removeprefix("bundled:").rsplit("@", 1)[0]
        if not source.startswith("bundled:") or identity not in bundle_ids:
            break
        revisions.append(revision)
        default = default or operation_id == f"bundled-default:{identity}"
        revision = request.get("expected_revision")
    # Activation follows this durable installation chain after a restart, too.
    # These fields describe preparation; they are not stored in package receipts.
    return {**receipt, "activation_revisions": revisions, "activate_default": default}


def install_defaults(store: ExtensionStore) -> list[dict[str, Any]]:
    """Prepare missing defaults and refresh unchanged, release-owned packages."""
    receipts = []
    for item in _manifest()["items"]:
        kind = item["kind"]
        names = [item["name"], *item.get("aliases", [])]
        bundle_ids = {item["bundle_id"], *item.get("aliases", [])}
        existing = False
        release_digest = None
        for name in names:
            store.recover(kind=kind, name=name)
            current = store.current(kind, name)
            target = store._unregistered_path(kind, name)
            existing = existing or bool(current or store.history(kind, name) or target.exists() or target.is_symlink())
            if current is None:
                continue
            _, request = _installation(store, kind, name, current["revision"])
            if request is None or not request["source"].startswith("bundled:"):
                continue  # Adopted/checkpointed content belongs to its author.
            identity = request["source"].removeprefix("bundled:").rsplit("@", 1)[0]
            if identity not in bundle_ids:
                continue
            source = f"bundled:{identity}@{item['version']}"
            if release_digest is None:
                with _bundle_source(item, name) as release:
                    release_digest = _content_manifest(release, kind=kind, name=name)["digest"]
            if request["source"] != source or current["digest"] != release_digest:
                try:
                    _, working = store._package(kind, name, None)
                    unchanged = _content_manifest(working, kind=kind, name=name)["digest"] == current["digest"]
                except PackageError:
                    unchanged = False
                if unchanged:
                    try:
                        current = install_bundle(store, identity,
                            operation_id=f"bundled-update:{identity}@{item['version']}:{release_digest}:{current['revision']}",
                            expected_revision=current["revision"])
                    except PackageConflict:
                        # A concurrent user change remains with its existing owner.
                        current = store.current(kind, name)
                        if current is None:
                            continue
            receipts.append(_activation_lineage(store, current, bundle_ids))
        if item.get("default") and not existing:
            receipt = install_bundle(store, item["bundle_id"],
                                     operation_id=f"bundled-default:{item['bundle_id']}")
            receipts.append(_activation_lineage(store, receipt, bundle_ids))
    return receipts
