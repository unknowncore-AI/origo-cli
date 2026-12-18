from __future__ import annotations

from contextlib import contextmanager, redirect_stdout
import json
import os
from pathlib import Path
import signal
import subprocess
import sys

from .environments import _run, _sha256, _write_json, probe
from .toolchain_environments import prepare_toolchain


def _manager(package, home):
    sys.path.insert(0, str(Path(package).absolute()))
    from seedenv.manager import Manager
    return Manager(home)


@contextmanager
def _environment(values):
    previous = {key: os.environ.get(key) for key in values}
    os.environ.update(values)
    try:
        yield
    finally:
        for key, value in previous.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value


def _candidates(component, entry):
    name = component["id"]
    if "components" in entry and name not in entry["components"]:
        return []
    if entry.get("software_id") and "components" not in entry and component["kind"] in {"python", "environment"}:
        return []
    commands = []
    if entry.get("command") and (component["kind"] in {"python", "environment"} or "components" in entry):
        commands.append(entry["command"])
    names = ["python", "python3"] if component["kind"] in {"python", "environment"} else component.get("commands", [])
    for name in names:
        command = entry.get("commands", {}).get(name)
        if command:
            command = [command] if isinstance(command, str) else command
            if command not in commands:
                commands.append(command)
    return commands


def _reuse(manager, selections, entries):
    _, components = manager.catalog.select(selections)
    reused = {}
    attempted = set()
    for entry in entries:
        for name in components:
            if name in reused:
                continue
            for command in _candidates(manager.catalog.components[name], entry):
                invocation = (name, tuple(command), tuple(sorted(entry.get("environment", {}).items())))
                if invocation in attempted:
                    continue
                attempted.add(invocation)
                with _environment(entry.get("environment", {})):
                    result = manager.reuse(selections, [{"command": command, "components": [name]}])
                if result["reused"]:
                    reused[name] = {"reference": entry.get("reference"),
                                    "command": result["reused"][0]["command"],
                                    "environment": entry.get("environment", {})}
                    break
    return reused


def _python(entry, destination, identity):
    if len(entry["command"]) != 1 or entry.get("environment"):
        raise ValueError("Python environment registration cannot represent prefix arguments or extra environment variables; use the returned command and environment")
    python = Path(entry["command"][0]).absolute()
    actual = probe(python)
    packages = _run([str(python), "-I", "-B", "-c",
        "import importlib.metadata,json; print(json.dumps(sorted((d.metadata['Name'],d.version) for d in importlib.metadata.distributions())))"],
        "Python package inventory", capture=True)
    regular = python.parent.name in {"bin", "Scripts"} and python.parent.parent.resolve() == Path(actual["prefix"]).resolve()
    receipt = {"format_version": 1, "kind": "python-environment" if regular else "python-runtime",
               "extension_python": str(python), "base": actual, "environment": actual,
               "source": {"kind": "seedenv", "component": entry["component"], "location": entry["location"]}}
    destination.mkdir(parents=True, exist_ok=True)
    receipt_path = destination / "aros-environment.json"
    lock_path = destination / "packages.json"
    _write_json(receipt_path, receipt)
    _write_json(lock_path, {"packages": json.loads(packages)})
    definition = {"kind": "python", **identity, "receipt_path": str(receipt_path),
                  "receipt_sha256": _sha256(receipt_path), "python_sha256": _sha256(python),
                  "lock_path": str(lock_path), "lock_sha256": _sha256(lock_path)}
    _write_json(destination / "environment-config.json", definition)
    return definition


def _toolchain(component, entry, destination, identity):
    if len(entry["command"]) != 1:
        raise ValueError("Toolchain registration cannot represent prefix arguments; use the returned command and environment")
    root = Path(entry["location"]).resolve(strict=True)
    name = Path(entry["command"][0]).name
    name = name[:-4] if name.lower().endswith(".exe") else name
    commands = entry.get("commands") or {name: entry["command"][0]}
    programs = {}
    for name, command in commands.items():
        if isinstance(command, list):
            if len(command) != 1:
                raise ValueError("Toolchain registration cannot represent prefix arguments; use the returned command and environment")
            command = command[0]
        programs[name] = Path(command).absolute().relative_to(root).as_posix()
    paths = list(dict.fromkeys(Path(path).parent.as_posix() for path in programs.values()))
    writable = {}
    if component.get("preparer") == "tex":
        writable = {"TEXMFHOME": "texmf-home", "TEXMFVAR": "texmf-var",
                    "TEXMFCONFIG": "texmf-config", "TEXMFCACHE": "texmf-var"}
    base = {}
    inherited = set(os.environ.get("PATH", "").split(os.pathsep))
    for name, value in entry.get("environment", {}).items():
        if name in writable:
            continue
        if name == "PATH":
            extra = [path for path in value.split(os.pathsep) if path and path not in inherited]
            paths = list(dict.fromkeys([*(Path(path).absolute().relative_to(root).as_posix() for path in extra), *paths]))
        else:
            base[name] = Path(value).relative_to(root).as_posix()
    return prepare_toolchain({"kind": "toolchain", **identity, "destination": str(destination), "root": str(root),
                              "executables": programs, "path_entries": paths,
                              "base_environment": base, "writable_environment": writable})


def _registration(payload, component, entry):
    destination = Path(payload["home"]).absolute() / "origo" / payload["execution_id"] / component["id"]
    existing = destination / "environment-config.json"
    if existing.is_file():
        return json.loads(existing.read_text(encoding="utf-8"))
    identity = {"id": "seedenv-" + component["id"], "version": payload["execution_id"],
                "backend_id": payload["backend_id"]}
    if payload.get("image_id"):
        identity["image_id"] = payload["image_id"]
    if component["kind"] in {"python", "environment"}:
        return _python(entry, destination, identity)
    if component["kind"] == "command":
        return _toolchain(component, entry, destination, identity)
    raise ValueError("This component uses its plugin or connector registration")


def work(payload):
    request = payload["request"]
    action = request["action"]
    if action not in {"plan", "prepare"}:
        raise ValueError("SeedEnv worker action must be plan or prepare")
    manager = _manager(payload["package"], payload["home"])
    selections = request.get("selections", [])
    reused = _reuse(manager, selections, payload.get("existing", []))
    if action == "plan":
        result = manager.plan(selections)
    else:
        result = manager.prepare_request({"selections": selections, "options": payload.get("options", request.get("options", {}))})
    used = {}
    for entry in result.get("actions", result.get("ready", [])):
        binding = reused.get(entry["component"])
        if binding and entry.get("command") == binding["command"]:
            used[entry["component"]] = binding
            if binding["environment"]:
                entry["environment"] = {**binding["environment"], **entry.get("environment", {})}
    references = list({json.dumps(binding["reference"], sort_keys=True): binding["reference"]
                       for binding in used.values() if binding["reference"] is not None}.values())
    registrations, errors, prepared = [], [], set()
    for entry in result.get("ready", []):
        if entry["component"] in used:
            continue
        invocation = json.dumps({key: entry.get(key) for key in ("command", "commands", "environment")}, sort_keys=True)
        if invocation in prepared:
            continue
        try:
            component = manager.catalog.components[entry["component"]]
            registrations.append(_registration(payload, component, entry))
            prepared.add(invocation)
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
            errors.append(f"{entry['component']}: {error}")
    return {"result": result, "registrations": registrations, "reused": references, "registration_errors": errors}


def _interrupt(signum, frame):
    raise KeyboardInterrupt()


def main():
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8")
    signal.signal(signal.SIGTERM, _interrupt)
    try:
        payload = json.load(sys.stdin)
        with redirect_stdout(sys.stderr):
            outcome = work(payload)
    except KeyboardInterrupt:
        print("SeedEnv preparation interrupted; completed software remains available", file=sys.stderr)
        return 130
    except (OSError, ValueError, RuntimeError, KeyError, TypeError) as error:
        print(f"SeedEnv preparation failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(outcome, ensure_ascii=False))
    result = outcome["result"]
    return 2 if result.get("failed") or result.get("pending") or outcome["registration_errors"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
