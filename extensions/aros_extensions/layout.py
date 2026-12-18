"""One extension registry and archive, separate from user-maintained packages."""
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path, PurePosixPath
import shutil
import stat
import subprocess
import uuid

STORE_PATH = "System/state/extensions"
LEGACY_STORE_PATH = "Extensions"
PACKAGE_PATHS = {"skill": "System/skills", "mcp": "System/mcp", "plugin": "System/plugins"}
ENVIRONMENT_PATH = "System/env"
_RECEIPT = ".workspace-layout-v2"


@contextmanager
def _metadata_parent(workspace: Path, path: Path, *, create=False, resolve_parent=True):
    from .packages import PackageConflict
    anchor = workspace.resolve(strict=True) if resolve_parent else workspace.absolute()
    parent = path.parent.resolve(strict=False) if resolve_parent else path.parent.absolute()
    if not parent.is_relative_to(anchor):
        raise PackageConflict("extension metadata is outside its research space")
    parts = parent.relative_to(anchor).parts
    if ".." in parts or path.name in {"", ".", ".."}:
        raise PackageConflict("extension metadata requires an owned path")
    workspace = workspace.resolve(strict=True)
    with ExitStack() as opened:
        if os.open in os.supports_dir_fd and os.mkdir in os.supports_dir_fd:
            flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
            directory = os.open(workspace, flags)
            opened.callback(os.close, directory)
            for part in parts:
                if create:
                    try:
                        os.mkdir(part, dir_fd=directory)
                    except FileExistsError:
                        pass
                directory = os.open(part, flags, dir_fd=directory)
                opened.callback(os.close, directory)
            yield directory, path.name
        else:
            directory = workspace
            if os.name == "nt":
                from ._windows_layout import directory as pinned_directory
                opened.enter_context(pinned_directory(directory))
            for part in parts:
                directory /= part
                if create:
                    directory.mkdir(exist_ok=True)
                if os.name == "nt":
                    opened.enter_context(pinned_directory(directory))
                else:
                    _directory(directory)
            yield None, directory / path.name


def _metadata_open(name, flags, directory):
    from .packages import PackageConflict
    if os.name == "nt":
        from ._windows_layout import open_metadata
        return open_metadata(name, flags)
    if directory is None and _exists(Path(name)):
        info = Path(name).lstat()
        if _is_alias(info) or not stat.S_ISREG(info.st_mode):
            raise PackageConflict("extension metadata requires a regular file")
    fd = os.open(name, flags | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0),
                 0o600, dir_fd=directory)
    if not stat.S_ISREG(os.fstat(fd).st_mode):
        os.close(fd)
        raise PackageConflict("extension metadata requires a regular file")
    return fd


def _relocate(workspace, source, destination, *, resolve_parent=True):
    with _metadata_parent(workspace, source, resolve_parent=resolve_parent) as (source_dir, source_name), _metadata_parent(
            workspace, destination, create=True, resolve_parent=resolve_parent) as (target_dir, target_name):
        os.replace(source_name, target_name, src_dir_fd=source_dir, dst_dir_fd=target_dir)


def _remove_tree(workspace, path):
    with _metadata_parent(workspace, path, resolve_parent=False) as (directory, name):
        if directory is not None:
            shutil.rmtree(name, dir_fd=directory)
        else:
            with ExitStack() as opened:
                if os.name == "nt":
                    from ._windows_layout import directory as pinned_directory
                    opened.enter_context(pinned_directory(name))
                else:
                    _directory(Path(name))
                for child in Path(name).iterdir():
                    info = child.lstat()
                    if _is_alias(info):
                        _remove_alias(child, info)
                    elif stat.S_ISDIR(info.st_mode):
                        _remove_tree(workspace, child)
                    else:
                        child.unlink()
            os.rmdir(name)


def _remove_directory(workspace, path):
    with _metadata_parent(workspace, path) as (directory, name):
        os.rmdir(name, dir_fd=directory)


def _directory_entries(workspace, path):
    with _metadata_parent(workspace, path) as (directory, name):
        if directory is None:
            with ExitStack() as opened:
                if os.name == "nt":
                    from ._windows_layout import directory as pinned_directory
                    opened.enter_context(pinned_directory(name))
                else:
                    _directory(Path(name))
                return [Path(name) / item for item in os.listdir(name)]
        fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
        try:
            return [path / item for item in os.listdir(fd)]
        finally:
            os.close(fd)


def _exists(path: Path) -> bool:
    # exists()/is_symlink() do not identify a dangling Windows junction.
    return os.path.lexists(path)


def _is_alias(info) -> bool:
    return (stat.S_ISLNK(info.st_mode)
            or bool(getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)))


def _directory(path: Path) -> None:
    from .packages import PackageError
    info = path.lstat()
    if not stat.S_ISDIR(info.st_mode) or _is_alias(info):
        raise PackageError(f"extension storage requires a real directory: {path.name}")


def workspace_of_store(root: Path) -> Path:
    return root.parents[2] if root.parts[-3:] == ("System", "state", "extensions") else root.parent


def store_relative_path(root: Path) -> str:
    return root.relative_to(workspace_of_store(root)).as_posix()


def workspace_store(workspace: str | Path) -> Path:
    """Locate existing state without creating directories or moving content."""
    from .packages import PackageConflict
    workspace = Path(workspace).resolve(strict=True)
    _directory(workspace)
    target, legacy = workspace / STORE_PATH, workspace / LEGACY_STORE_PATH
    for part in (workspace / "System", workspace / "System/state", target):
        if _exists(part):
            _directory(part)
    if _exists(legacy):
        # Only the exact compatibility redirect made during migration is valid.
        if legacy.resolve() == target and target.is_dir():
            return target
        _directory(legacy)
        if (target / "extensions.sqlite3").exists():
            raise PackageConflict("two extension registries exist; preserve both and resolve their ownership before updating")
        return legacy
    return target


@contextmanager
def _layout_lock(workspace: Path):
    path = workspace / "System/state/extension-layout.lock"
    with _metadata_parent(workspace, path, create=True) as (directory, name), os.fdopen(
            _metadata_open(name, os.O_CREAT | os.O_RDWR, directory), "a+b") as stream:
        if os.name == "nt":
            import msvcrt
            if stream.seek(0, 2) == 0:
                stream.write(b"\0")
                stream.flush()
            stream.seek(0)
            msvcrt.locking(stream.fileno(), msvcrt.LK_LOCK, 1)
            try:
                yield
            finally:
                stream.seek(0)
                msvcrt.locking(stream.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl
            fcntl.flock(stream.fileno(), fcntl.LOCK_EX)
            try:
                yield
            finally:
                fcntl.flock(stream.fileno(), fcntl.LOCK_UN)


def _read_receipt(path: Path):
    from .packages import PackageConflict
    try:
        with _metadata_parent(workspace_of_store(path.parent), path) as (directory, name), os.fdopen(
                _metadata_open(name, os.O_RDONLY, directory), "r", encoding="utf-8") as stream:
            data = stream.read()
    except FileNotFoundError:
        return None
    # The first receipt was an empty marker. It proves relocation, but cannot
    # identify the target of an alias that has already become stale.
    if not data:
        return {"from": LEGACY_STORE_PATH, "to": STORE_PATH}
    try:
        record = json.loads(data)
    except ValueError as error:
        raise PackageConflict("extension migration receipt is invalid; existing files were preserved") from error
    if not isinstance(record, dict) or record.get("from") != LEGACY_STORE_PATH or record.get("to") != STORE_PATH:
        raise PackageConflict("extension migration receipt describes another layout; existing files were preserved")
    moves = record.get("packages", [])
    if not isinstance(moves, list) or any(not isinstance(move, dict)
            or _migration_destination(move.get("from")) is None
            or _migration_destination(move.get("from")) != move.get("to") for move in moves):
        raise PackageConflict("extension migration receipt contains an unknown package relocation")
    return record


def _migration_destination(source):
    if not isinstance(source, str) or "\\" in source:
        return None
    path = PurePosixPath(source)
    if path.is_absolute() or any(part in {".", ".."} for part in source.split("/")):
        return None
    for kind, legacy in (("skill", "Skills"), ("mcp", "MCP"), ("plugin", "Plugins")):
        for old in (legacy, STORE_PATH + "/" + legacy):
            if source == old:
                return PACKAGE_PATHS[kind]
    for prefix in (PACKAGE_PATHS["plugin"], "Plugins", STORE_PATH + "/Plugins"):
        parent = PurePosixPath(prefix)
        if path.parent == parent and path.name:
            return ENVIRONMENT_PATH + "/" + path.name
    return None


def _write_receipt(path: Path, record) -> None:
    with _metadata_parent(workspace_of_store(path.parent), path) as (directory, name):
        staged = _RECEIPT + "." + uuid.uuid4().hex
        if directory is None:
            staged = Path(name).with_name(staged)
        stream = os.fdopen(_metadata_open(staged, os.O_WRONLY | os.O_CREAT | os.O_EXCL, directory),
                           "w", encoding="utf-8")
        try:
            with stream:
                json.dump(record, stream, ensure_ascii=False)
                stream.flush()
                os.fsync(stream.fileno())
            os.replace(staged, name, src_dir_fd=directory, dst_dir_fd=directory)
        finally:
            try:
                os.unlink(staged, dir_fd=directory)
            except FileNotFoundError:
                pass


def _directory_alias(legacy: Path, target: Path, *, workspace=None, directory_aliases=None) -> bool:
    if directory_aliases is not None:
        alias = {"from": legacy.relative_to(workspace).as_posix(), "to": target.relative_to(workspace).as_posix()}
        for parent in directory_aliases:
            if alias["from"].startswith(parent["from"] + "/"):
                alias["from"] = parent["to"] + alias["from"][len(parent["from"]):]
        source = workspace / alias["from"]
        source = source.parent.resolve(strict=True) / source.name
        with _metadata_parent(workspace, source, resolve_parent=False):
            alias["from"] = source.relative_to(workspace).as_posix()
        if alias not in directory_aliases:
            directory_aliases.append(alias)
        return False
    if workspace is not None:
        with _metadata_parent(workspace, legacy, create=True) as (directory, name):
            if directory is not None:
                os.symlink(os.path.relpath(target, legacy.parent), name,
                           target_is_directory=True, dir_fd=directory)
            else:
                _directory_alias(Path(name), target)
            return True
    if os.name == "nt":
        subprocess.run('cmd.exe /d /v:off /c mklink /J "%AROS_LAYOUT_LINK%" "%AROS_LAYOUT_TARGET%"',
                       env={**os.environ, "AROS_LAYOUT_LINK": str(legacy), "AROS_LAYOUT_TARGET": str(target)},
                       check=True, capture_output=True, creationflags=subprocess.CREATE_NO_WINDOW)
    else:
        legacy.symlink_to(os.path.relpath(target, legacy.parent), target_is_directory=True)
    return True


def _remove_alias(path: Path, info, *, workspace=None) -> None:
    if workspace is not None:
        with _metadata_parent(workspace, path) as (directory, name):
            if os.name == "nt" and info.st_file_attributes & stat.FILE_ATTRIBUTE_DIRECTORY:
                os.rmdir(name, dir_fd=directory)
            else:
                os.unlink(name, dir_fd=directory)
            return
    if os.name == "nt" and info.st_file_attributes & stat.FILE_ATTRIBUTE_DIRECTORY:
        path.rmdir()  # Remove the junction itself; never recurse into its target.
    else:
        path.unlink()


def _migrate_registry(workspace: str | Path, *, directory_aliases=None) -> Path:
    """Relocate metadata once; retain old executable paths as a single-source alias.

    Call while preparing/upgrading the workspace, before opening its stores.
    Old store-relative working packages and every archive/journal move together;
    their version and operation identities therefore remain unchanged.
    """
    from .packages import PackageConflict
    workspace = Path(workspace).resolve(strict=True)
    _directory(workspace)
    target, legacy = workspace / STORE_PATH, workspace / LEGACY_STORE_PATH
    with _layout_lock(workspace):
        if _exists(target):
            _directory(target)
        receipt = target / _RECEIPT
        record = _read_receipt(receipt)
        if _exists(legacy) and _is_alias(info := legacy.lstat()):
            actual = os.readlink(legacy)
            if legacy.resolve() == target and target.is_dir():
                # Backfill an old receipt only while its alias is still valid.
                if record is not None and "alias_target" not in record:
                    _write_receipt(receipt, {**record, "alias_target": actual})
                return target
            if record is None or record.get("alias_target") != actual:
                raise PackageConflict("existing Extensions alias has no matching migration target; it was preserved")
            # Only a recorded target allows replacing an old absolute junction.
            # Its former destination may now belong to an unrelated workspace.
            _remove_alias(legacy, info, workspace=workspace)
        elif _exists(legacy) and record is not None and "alias_target" in record:
            raise PackageConflict("a real directory replaced the managed Extensions alias; it was preserved")
        source = workspace_store(workspace)
        if source == legacy:
            if target.exists():
                if _directory_entries(workspace, target):
                    raise PackageConflict("extension migration destination is not empty; existing files were preserved")
                _remove_directory(workspace, target)
            # Record intent before moving so an interrupted migration can repair
            # its alias without copying the registry or package archives.
            record = _read_receipt(legacy / _RECEIPT) or {"from": LEGACY_STORE_PATH, "to": STORE_PATH}
            if "alias_target" in record:
                raise PackageConflict("a migrated extension tree occupies the legacy path; it was preserved")
            _write_receipt(legacy / _RECEIPT, record)
            _relocate(workspace, legacy, target)
        if (target.is_dir() and record is not None and record.get("registry_moved", True)
                and not _exists(legacy)):
            if _directory_alias(legacy, target, workspace=workspace, directory_aliases=directory_aliases):
                _write_receipt(receipt, {**record, "alias_target": os.readlink(legacy)})
        return target


def package_location(receipt: dict, root: Path) -> dict:
    """Project a historical command's working location without changing its result."""
    if "path" not in receipt or "kind" not in receipt or "version_path" not in receipt:
        return receipt
    record = _read_receipt(root / _RECEIPT)
    if not record or not record.get("packages"):
        return receipt
    path = receipt["path"]
    if receipt.get("working_copy_base", "store") == "store":
        path = (Path(store_relative_path(root)) / path).as_posix()
    for move in record["packages"]:
        try:
            suffix = Path(path).relative_to(move["from"])
        except ValueError:
            continue
        path = (Path(move["to"]) / suffix).as_posix()
    if path == receipt["path"] and receipt.get("working_copy_base") == "workspace":
        return receipt
    return {**receipt, "path": path, "working_copy_base": "workspace"}


def _move_packages(workspace: Path, target: Path, record: dict, old: str, current: str, *, directory_aliases=None) -> None:
    """Rename one owned tree; the receipt repairs interrupted moves and old aliases."""
    from .packages import PackageConflict
    source, destination = workspace / old, workspace / current
    moves = record.setdefault("packages", [])
    move = next((item for item in moves if item["from"] == old), None)
    if not _exists(source) and move is None:
        return
    if move is not None and move["to"] != current:
        raise PackageConflict(f"package migration already assigns {old} to {move['to']}")
    if _exists(source) and _is_alias(info := source.lstat()):
        actual = os.readlink(source)
        if destination.is_dir() and source.resolve() == destination.resolve():
            if move is None:
                # A user-selected alias already points at the canonical tree;
                # keep it without claiming ownership or changing its target.
                return
            move["alias_target"] = actual
            _write_receipt(target / _RECEIPT, record)
        else:
            if move is None or move.get("alias_target") != actual:
                raise PackageConflict(f"existing package alias {old} was preserved; its migration target is unknown")
            if not _exists(destination):
                return
            _directory(destination)
            _remove_alias(source, info, workspace=workspace)
    elif _exists(source):
        _directory(source)
        if move and "alias_target" in move:
            raise PackageConflict(f"a real directory replaced the managed package alias {old}; it was preserved")
        if _exists(destination):
            _directory(destination)
            # Roots may already hold newly installed, disjoint packages. Never
            # merge two versions of one package or overwrite a user's files.
            for entry in _directory_entries(workspace, source):
                if _exists(destination / entry.name):
                    raise PackageConflict(f"both {old}/{entry.name} and {current}/{entry.name} contain content; neither was overwritten")
        if move is None:
            move = {"from": old, "to": current}
            moves.append(move)
            _write_receipt(target / _RECEIPT, record)
        if destination.exists():
            for entry in _directory_entries(workspace, source):
                _relocate(workspace, entry, destination / entry.name)
            _remove_directory(workspace, source)
        else:
            _relocate(workspace, source, destination)
    if move is not None and not _exists(source):
        _directory(destination)
        if _directory_alias(source, destination, workspace=workspace, directory_aliases=directory_aliases):
            move["alias_target"] = os.readlink(source)
            _write_receipt(target / _RECEIPT, record)
    if move is not None and "alias_target" in move:
        # Publish composed legacy paths as well, so native logical readers can
        # select the longest matching prefix without repeating our migration.
        for parent in list(moves):
            if not old.startswith(parent["to"] + "/"):
                continue
            previous = parent["from"] + old[len(parent["to"]):]
            if not any(item["from"] == previous for item in moves):
                moves.append({"from": previous, "to": current, "alias_target": move["alias_target"]})
                _write_receipt(target / _RECEIPT, record)


def migrate_workspace_store(workspace: str | Path, *, directory_aliases=None) -> Path:
    """Upgrade the one registry and move working packages, preserving fixed versions."""
    from contextlib import closing
    from .packages import ExtensionStore, _json
    workspace = Path(workspace).resolve(strict=True)
    target = _migrate_registry(workspace, directory_aliases=directory_aliases)
    with _layout_lock(workspace):
        record = _read_receipt(target / _RECEIPT) if target.exists() else None
        record = record or {"from": LEGACY_STORE_PATH, "to": STORE_PATH, "registry_moved": False}
        with closing(ExtensionStore(target, working_root=workspace, create_working=False)) as store:
            # Recover already-authorized edits against their original paths
            # before moving them. Read bindings/archives keep their identities.
            store.recover()
            for kind, legacy in (("skill", "Skills"), ("mcp", "MCP"), ("plugin", "Plugins")):
                _move_packages(workspace, target, record, legacy, PACKAGE_PATHS[kind], directory_aliases=directory_aliases)
                _move_packages(workspace, target, record, STORE_PATH + "/" + legacy, PACKAGE_PATHS[kind],
                               directory_aliases=directory_aliases)
            # Windows junctions may retain the old absolute research root after
            # the whole workspace moves. Repair only recorded package aliases.
            for move in list(record.get("packages", [])):
                _move_packages(workspace, target, record, move["from"], move["to"], directory_aliases=directory_aliases)
            # Resolve physical working locations before reading manifests. This
            # does not modify historical receipts or captured Run selections.
            with store._transaction():
                for row in store.db.execute("SELECT kind,name,receipt FROM installed").fetchall():
                    receipt = package_location(json.loads(row["receipt"]), target)
                    store.db.execute("UPDATE installed SET receipt=? WHERE kind=? AND name=?",
                                     (_json(receipt), row["kind"], row["name"]))
            # Each environment remains an intact plugin, with all of its own
            # Skills/MCP/resources. External programs and data are references.
            plugins = workspace / PACKAGE_PATHS["plugin"]
            if plugins.is_dir():
                for package in sorted(_directory_entries(workspace, plugins)):
                    if package.is_symlink() or _is_alias(package.lstat()) or not package.is_dir():
                        continue
                    receipt = store.current("plugin", package.name)
                    metadata = store._catalog_item(receipt, include_resources=False) if receipt else {}
                    captured = target / receipt["version_path"] if receipt else None
                    if ("environment" not in metadata and not store._environment_package(package, owned=True)
                            and not (captured and store._environment_package(captured, owned=True))):
                        continue
                    _move_packages(workspace, target, record,
                                   PACKAGE_PATHS["plugin"] + "/" + package.name,
                                   ENVIRONMENT_PATH + "/" + package.name, directory_aliases=directory_aliases)
            with store._transaction():
                for row in store.db.execute("SELECT kind,name,receipt FROM installed").fetchall():
                    receipt = package_location(json.loads(row["receipt"]), target)
                    store.db.execute("UPDATE installed SET receipt=? WHERE kind=? AND name=?",
                                     (_json(receipt), row["kind"], row["name"]))
    return target
