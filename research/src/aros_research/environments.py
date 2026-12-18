"""Prepare versioned Python environments or installed toolchain manifests.

Run ``python -m aros_research.environments --request-file request.json`` or
provide the same JSON on stdin. Only the finished EnvironmentConfig is written
to stdout, or its workspace file reference when --reference-root is supplied.
Python and pip diagnostics go to stderr.
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path, PurePath, PureWindowsPath
import subprocess
import sys
from typing import Any, Mapping
from urllib.parse import quote


PROBE = """
import json, sys, sysconfig
print(json.dumps({
    'prefix': sys.prefix,
    'python': sys.version,
    'implementation': sys.implementation.name,
    'abi': sysconfig.get_config_var('SOABI'),
    'platform': sysconfig.get_platform(),
    'site_packages': list(dict.fromkeys([
        sysconfig.get_path('purelib'), sysconfig.get_path('platlib')
    ])),
}))
"""

_PYTHON_FLAGS = ["-I", "-B", "-X", "utf8"]
_REQUEST_FIELDS = {
    "id", "version", "destination", "base_python", "shared_base",
    "requirements", "requirements_files", "no_index", "find_links", "cache_dir",
    "backend_id", "image_id",
}


class PreparationError(RuntimeError):
    """A child command failed; its diagnostics have already reached stderr."""


def _sha256(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def _write_json(path: Path, value: dict) -> None:
    temporary = path.with_name(path.name + ".tmp")
    temporary.write_text(
        json.dumps(value, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    temporary.replace(path)


@contextmanager
def _installation_lock(path: Path):
    import portalocker

    path.parent.mkdir(parents=True, exist_ok=True)
    # The job owns cancellation. Windows' raw blocking lock has a bounded
    # wait, so use the library's nonblocking retry loop until the owner exits.
    with portalocker.Lock(
        path, mode="a+b", flags=portalocker.LOCK_EX | portalocker.LOCK_NB,
        timeout=float("inf"),
    ):
        yield


def _preparation_signature(request: Mapping[str, Any]) -> dict:
    signature = {key: value for key, value in request.items()
                 if key not in {"cache_dir", "no_index"} and value not in (None, [], False)}
    if signature.get("backend_id") == "local":
        signature.pop("backend_id")
    if request.get("preset") == "research-tex":
        signature.pop("base_python", None)
    if request.get("requirements_files"):
        signature["requirements_files"] = [
            {"path": str(Path(path).resolve()), "sha256": _sha256(Path(path))}
            for path in _strings(request, "requirements_files")
        ]
    return signature


def _run(
    command: list[str], stage: str, *, capture: bool = False,
    env: dict[str, str] | None = None, cwd: Path | None = None,
) -> str:
    result = subprocess.run(
        command, stdout=subprocess.PIPE if capture else sys.stderr,
        stderr=sys.stderr, text=True, encoding="utf-8", errors="replace", env=env, cwd=cwd,
    )
    if result.returncode:
        # Do not echo argv: dependency URLs can contain private credentials.
        raise PreparationError(f"{stage} failed (exit {result.returncode})")
    return result.stdout if capture else ""


def probe(python: Path) -> dict:
    return json.loads(_run(
        [str(python), *_PYTHON_FLAGS, "-c", PROBE], "Python probe", capture=True,
    ))


def _venv_python(destination: PurePath) -> PurePath:
    if isinstance(destination, PureWindowsPath):
        return destination / "Scripts" / "python.exe"
    return destination / "bin" / "python"


def _create_environment(
    base_python: Path, destination: Path, *,
    shared_base: tuple[str, Path] | None = None, with_pip: bool = True,
    preparation_request: dict | None = None, resume: bool = False,
) -> dict:
    # Resolving an interpreter symlink would discard the selected venv.
    base_python = base_python.absolute()
    destination = destination.resolve()
    base = probe(base_python)
    if destination.is_relative_to(Path(base["prefix"]).resolve()):
        raise ValueError("The environment destination must be outside the shared base or source Python")
    if sys.prefix != sys.base_prefix and destination.is_relative_to(Path(sys.prefix).resolve()):
        raise ValueError("The environment destination must be outside the product Python environment")
    source: dict[str, Any] = {"kind": "interpreter", "python": str(base_python)}
    if shared_base is not None:
        base_id, lock_path = shared_base
        if not base_id.strip():
            raise ValueError("A versioned base ID is required")
        lock_path = lock_path.resolve()
        source.update(
            kind="shared-base", id=base_id, lock_path=str(lock_path),
            lock_sha256=_sha256(lock_path),
        )
    if destination.exists() and not resume:
        raise FileExistsError(f"Refusing to modify an existing environment: {destination}")
    destination.mkdir(parents=True, exist_ok=resume)
    if preparation_request is not None and not resume:
        # Only this matching request may resume an unpublished destination.
        _write_json(destination / "preparation-request.json", preparation_request)
    receipt_path = destination / "aros-environment.json"
    receipt = None
    if resume and receipt_path.is_file():
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
        if receipt["source"] != source or receipt["base"] != base:
            raise ValueError("The Python base changed during preparation; select a new version and destination")
    else:
        command = [str(base_python), *_PYTHON_FLAGS, "-m", "venv"]
        if not with_pip:
            command.append("--without-pip")
        _run([*command, str(destination)], "venv creation")
    python = Path(_venv_python(destination))
    extension = probe(python)
    if Path(extension["prefix"]).resolve() != destination:
        raise PreparationError("Prepared Python does not enter the requested environment")
    for field in ("python", "implementation", "abi", "platform"):
        if base[field] != extension[field]:
            raise PreparationError(f"Source and project Python disagree on {field}")
    if receipt is not None:
        if receipt["extension_python"] != str(python):
            raise ValueError("The prepared Python path changed")
        return receipt
    if shared_base is not None:
        # --system-site-packages selects the system, not a chosen parent venv.
        # addsitedir preserves the base's own .pth files after project packages.
        imports = "".join(
            f"import site; site.addsitedir({ascii(path)})\n" for path in base["site_packages"]
        )
        for site_packages in extension["site_packages"]:
            site_path = Path(site_packages)
            site_path.mkdir(parents=True, exist_ok=True)
            (site_path / "_aros_shared_base.pth").write_text(imports, encoding="utf-8")
    receipt = {
        "format_version": 1,
        "kind": "python-project-extension" if shared_base else "python-environment",
        "source": source,
        "inherits_base_packages": shared_base is not None,
        "base_python": str(base_python),
        "base": base,
        "extension_python": str(python),
        "environment": extension,
    }
    if shared_base is not None:
        receipt.update(
            declared_base_id=source["id"], base_lock_sha256=source["lock_sha256"],
        )
    return receipt


def create_extension(
    base_python: Path, base_lock: Path, base_id: str, destination: Path, *,
    with_pip: bool = True,
) -> dict:
    """Compatibility API for the original checkout helper (no package installs)."""
    receipt = _create_environment(
        base_python, destination, shared_base=(base_id, base_lock), with_pip=with_pip,
    )
    _write_json(destination.resolve() / "aros-environment.json", receipt)
    return receipt


def _text(value: Any, field: str) -> str:
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{field} must be a nonempty string")
    return value


def _strings(request: Mapping[str, Any], field: str) -> list[str]:
    value = request.get(field, [])
    if not isinstance(value, list):
        raise ValueError(f"{field} must be a list of strings")
    return [_text(item, field) for item in value]


def _pip_environment(python: Path, *, install: bool) -> dict[str, str]:
    env = os.environ.copy()
    # Filesystem config must not redirect a project install to another prefix.
    # Index/auth/certificate settings can still be supplied through Job env.
    for key in list(env):
        upper = key.upper()
        if upper.startswith("PIP_") and (
            not install or upper in {
                "PIP_TARGET", "PIP_PREFIX", "PIP_ROOT", "PIP_USER",
                "PIP_DRY_RUN", "PIP_LOG", "PIP_REPORT", "PIP_PYTHON",
                "PIP_REQUIREMENT", "PIP_EDITABLE", "PIP_CONSTRAINT",
            }
        ):
            del env[key]
    env.update(
        PIP_CONFIG_FILE=os.devnull, PIP_NO_INPUT="1",
        PIP_DISABLE_PIP_VERSION_CHECK="1", PIP_PROGRESS_BAR="off",
        PIP_USER="0", PYTHONDONTWRITEBYTECODE="1",
        VIRTUAL_ENV=str(python.parent.parent),
    )
    env["PATH"] = str(python.parent) + os.pathsep + env.get("PATH", "")
    return env


def prepare_environment(request: Mapping[str, Any]) -> dict:
    """Prepare a version and return its completed Execution EnvironmentConfig.

    Required JSON fields: id, version, destination, base_python.
    Optional: shared_base={id, lock_path}, requirements=[], requirements_files=[],
    no_index=False, find_links=[], cache_dir. A preset selects scientific-python
    or research-tex; Host/--reference-root supplies shared software/cache roots.
    Relative paths use the Job working directory.
    Index credentials belong in the process environment, not this request.
    Python requests resume their own unfinished destination on an exact retry.
    """
    if not isinstance(request, Mapping):
        raise ValueError("The environment request must be a JSON object")
    if request.get("preset") is not None:
        from .environment_presets import prepare_preset
        return prepare_preset(request)
    if request.get("kind") == "toolchain":
        from .toolchain_environments import prepare_toolchain
        return prepare_toolchain(request)
    return _prepare_python(request)


def _prepare_python(
    request: Mapping[str, Any], *, preparation_request: Mapping[str, Any] | None = None,
) -> dict:
    unknown = set(request) - _REQUEST_FIELDS
    if unknown:
        raise ValueError(f"Unknown environment request fields: {', '.join(sorted(unknown))}")
    identity = {field: _text(request.get(field), field) for field in ("id", "version")}
    destination = Path(_text(request.get("destination"), "destination")).resolve()
    base_python = Path(_text(request.get("base_python"), "base_python")).absolute()
    requirements = _strings(request, "requirements")
    requirements_files = [Path(path).resolve() for path in _strings(request, "requirements_files")]
    find_links = _strings(request, "find_links")
    cache_dir = None
    if request.get("cache_dir") is not None:
        cache_dir = Path(_text(request["cache_dir"], "cache_dir")).resolve()
        cache_dir.mkdir(parents=True, exist_ok=True)
    no_index = request.get("no_index", False)
    if not isinstance(no_index, bool):
        raise ValueError("no_index must be a boolean")
    shared_base = None
    if request.get("shared_base") is not None:
        shared = request["shared_base"]
        if not isinstance(shared, dict) or set(shared) != {"id", "lock_path"}:
            raise ValueError("shared_base must contain id and lock_path")
        shared_base = (
            _text(shared["id"], "shared_base.id"),
            Path(_text(shared["lock_path"], "shared_base.lock_path")),
        )
    requirement_sources = [
        {"path": str(path), "sha256": _sha256(path)} for path in requirements_files
    ]
    signature = _preparation_signature(preparation_request or request)
    saved_request = destination / "preparation-request.json"
    with _installation_lock(destination.parent / (destination.name + ".lock")):
        resume = saved_request.is_file()
        if resume:
            if json.loads(saved_request.read_text(encoding="utf-8")) != signature:
                raise ValueError("This destination was prepared with a different request; select a new version and destination")
            completed = destination / "environment-config.json"
            if completed.is_file():
                return json.loads(completed.read_text(encoding="utf-8"))
        receipt = _create_environment(
            base_python, destination, shared_base=shared_base,
            preparation_request=signature, resume=resume,
        )
        receipt_path = destination / "aros-environment.json"
        # The receipt also retains completed preparation stages. Registration
        # becomes available only when environment-config.json is published.
        _write_json(receipt_path, receipt)
        python = Path(receipt["extension_python"])
        pip = [str(python), *_PYTHON_FLAGS, "-m", "pip"]
        if cache_dir is not None:
            pip.extend(["--cache-dir", str(cache_dir / "pip")])
        if not receipt.get("dependencies_installed", False):
            if requirements or requirements_files:
                command = [*pip, "install"]
                if no_index:
                    command.append("--no-index")
                for link in find_links:
                    command.extend(["--find-links", link])
                for path in requirements_files:
                    command.extend(["--requirement", str(path)])
                _run(
                    [*command, "--", *requirements], "dependency installation",
                    env=_pip_environment(python, install=True),
                )
            receipt["dependencies_installed"] = True
            _write_json(receipt_path, receipt)
        lock = _run(
            [*pip, "freeze", "--all"], "installed dependency freeze", capture=True,
            env=_pip_environment(python, install=False),
        )
        actual = probe(python)
        if Path(actual["prefix"]).resolve() != destination:
            raise PreparationError("Prepared Python does not enter the requested environment")
        for field in ("python", "implementation", "abi", "platform"):
            if actual[field] != receipt["base"][field]:
                raise PreparationError(f"Prepared Python changed its {field}")
        lock_path = destination / "requirements.lock"
        lock_path.write_text(lock, encoding="utf-8")
        receipt.update(
            **identity, environment=actual, requirements_files=requirement_sources,
            lock={"path": str(lock_path), "sha256": _sha256(lock_path), "format": "pip-freeze-all"},
        )
        _write_json(receipt_path, receipt)
        definition = {
            "kind": "python", **identity, "backend_id": request.get("backend_id", "local"),
            "receipt_path": str(receipt_path), "receipt_sha256": _sha256(receipt_path),
            "python_sha256": _sha256(python),
            "lock_path": str(lock_path), "lock_sha256": _sha256(lock_path),
        }
        if request.get("image_id"):
            definition["image_id"] = request["image_id"]
        _write_json(destination / "environment-config.json", definition)
        return definition


def _workspace_relative(path: Path, root: Path) -> Path:
    try:
        return path.relative_to(root)
    except ValueError:
        for parent in path.parents:
            try:
                if parent.samefile(root / parent.name):
                    return Path(parent.name) / path.relative_to(parent)
            except FileNotFoundError:
                continue
        raise


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--request-file", type=Path)
    parser.add_argument("--reference-root", type=Path,
                        help="Return the prepared file reference relative to this workspace")
    args = parser.parse_args(argv)
    try:
        if args.request_file:
            with args.request_file.open(encoding="utf-8") as source:
                request = json.load(source)
        else:
            request = json.load(sys.stdin)
        reference = None
        if args.reference_root and isinstance(request, Mapping):
            root = args.reference_root.resolve()
            destination = Path(_text(request.get("destination"), "destination")).resolve()
            relative = _workspace_relative(destination / "environment-config.json", root)
            reference = "workspace:///" + quote(relative.as_posix(), safe="/")
            if request.get("kind") != "toolchain":
                request.setdefault("cache_dir", str(root / "System/cache/environments"))
            if request.get("preset") is not None:
                request.setdefault("software_dir", str(root / "System/software"))
        definition = prepare_environment(request)
    except (OSError, ValueError, PreparationError) as error:
        print(f"Environment preparation failed: {error}", file=sys.stderr)
        return 1
    result = definition if reference is None else {
        "id": definition["id"], "version": definition["version"],
        "kind": definition["kind"], "environment_file": reference,
    }
    print(json.dumps(result))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
