#!/usr/bin/env python3
"""Lean compiler, environment, and declaration-assumption reports."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


SCRIPT_PATH = Path(__file__).resolve()
USER_ROOT = Path.cwd().resolve()
PROJECT = ""
DEFAULT_TIMEOUT_SEC = 180
_DECLARATION_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_'.]*$")
_PLACEHOLDER_RE = re.compile(r"\b(?:sorry|admit)\b")
_SOURCE_AXIOM_RE = re.compile(
    r"(?m)^\s*(?:(?:private|protected)\s+)?axiom\s+"
)


def _emit(payload: dict) -> None:
    print(json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True))


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def _project() -> Path:
    raw = PROJECT or os.environ.get("LEAN_PROJECT", "").strip() or os.environ.get("AROS_LEAN_PROJECT", "").strip()
    if not raw:
        raise RuntimeError("Select a Lean project with --project or LEAN_PROJECT")
    project = Path(raw).resolve()
    if not project.is_dir() or not any((project / name).is_file() for name in ("lakefile.toml", "lakefile.lean")):
        raise RuntimeError("the configured Lean project is unavailable")
    return project


def _lake() -> str:
    executable = shutil.which("lake")
    if not executable:
        raise RuntimeError("lake is unavailable in the Agent runtime")
    return executable


def _user_file(value: str, *, must_exist: bool = True) -> Path:
    path = Path(value)
    if not path.is_absolute():
        path = USER_ROOT / path
    path = path.resolve()
    try:
        path.relative_to(USER_ROOT)
    except ValueError as exc:
        raise RuntimeError("proof paths must remain inside the user workspace") from exc
    if must_exist and (not path.is_file() or path.is_symlink()):
        raise RuntimeError("Lean source is not a regular user-workspace file")
    if path.suffix.lower() != ".lean":
        raise RuntimeError("Lean source must use the .lean suffix")
    return path


def _user_output(value: str) -> Path:
    path = Path(value)
    if not path.is_absolute():
        path = USER_ROOT / path
    path = path.resolve()
    try:
        path.relative_to(USER_ROOT)
    except ValueError as exc:
        raise RuntimeError(
            "certificate paths must remain inside the user workspace"
        ) from exc
    if path.exists() and (path.is_symlink() or not path.is_file()):
        raise RuntimeError("certificate target must be a regular file")
    return path


def _strip_comments_and_strings(source: str) -> str:
    output: list[str] = []
    index = 0
    block_depth = 0
    in_string = False
    while index < len(source):
        pair = source[index:index + 2]
        char = source[index]
        if block_depth:
            if pair == "/-":
                block_depth += 1
                index += 2
            elif pair == "-/":
                block_depth -= 1
                index += 2
            else:
                index += 1
            continue
        if in_string:
            if char == "\\":
                index += 2
            elif char == '"':
                in_string = False
                index += 1
            else:
                index += 1
            continue
        if pair == "/-":
            block_depth = 1
            index += 2
        elif pair == "--":
            newline = source.find("\n", index + 2)
            index = len(source) if newline < 0 else newline
        elif char == '"':
            in_string = True
            index += 1
        else:
            output.append(char)
            index += 1
    return "".join(output)


def _source_policy(path: Path) -> dict:
    clean = _strip_comments_and_strings(
        path.read_text(encoding="utf-8", errors="replace")
    )
    return {
        "placeholders": sorted(set(_PLACEHOLDER_RE.findall(clean))),
        "declares_axiom": bool(_SOURCE_AXIOM_RE.search(clean)),
    }


def _run_lean(path: Path, timeout_sec: int) -> dict:
    project = _project()
    command = [_lake(), "env", "lean", str(path)]
    try:
        completed = subprocess.run(
            command,
            cwd=project,
            text=True,
            capture_output=True,
            timeout=timeout_sec,
            check=False,
        )
    except subprocess.TimeoutExpired as exc:
        return {
            "ok": False,
            "returncode": None,
            "timed_out": True,
            "stdout": str(exc.stdout or "")[-8000:],
            "stderr": str(exc.stderr or "")[-8000:],
            "command": "lake env lean <user-proof-file>",
        }
    return {
        "ok": completed.returncode == 0,
        "returncode": completed.returncode,
        "timed_out": False,
        "stdout": completed.stdout[-8000:],
        "stderr": completed.stderr[-8000:],
        "command": "lake env lean <user-proof-file>",
    }


def _runtime_identity() -> dict:
    project = _project()
    version = subprocess.run(
        [_lake(), "env", "lean", "--version"],
        cwd=project,
        text=True,
        capture_output=True,
        timeout=30,
        check=False,
    )
    identity = {
        "project": str(project),
        "lean_version": (version.stdout or version.stderr).strip(),
    }
    for name in ("lean-toolchain", "lake-manifest.json"):
        path = project / name
        identity[f"{name}_sha256"] = _sha256(path) if path.is_file() else ""
    return identity


def _check_report(path: Path, args: argparse.Namespace) -> dict:
    policy = _source_policy(path)
    compile_result = _run_lean(path, args.timeout)
    accepted = (
        compile_result["ok"]
        and (args.allow_placeholders or not policy["placeholders"])
        and (args.allow_source_axioms or not policy["declares_axiom"])
    )
    return {
        "status": "accepted" if accepted else "rejected",
        "source": str(path.relative_to(USER_ROOT)),
        "source_sha256": _sha256(path),
        "source_policy": policy,
        "compile": compile_result,
        "runtime": _runtime_identity(),
    }


def _probe(args: argparse.Namespace) -> int:
    cache = USER_ROOT / ".cache" / "lean-proof"
    cache.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=cache) as temporary:
        source = Path(temporary) / "Probe.lean"
        source.write_text(
            "import Mathlib\nexample (n : Nat) : n + 0 = n := by simp\n",
            encoding="utf-8",
        )
        compile_result = _run_lean(source, args.timeout)
    payload = {
        "status": "ready" if compile_result["ok"] else "unavailable",
        "runtime": _runtime_identity(),
        "mathlib_probe": compile_result,
    }
    _emit(payload)
    return 0 if compile_result["ok"] else 1


def _check(args: argparse.Namespace) -> int:
    report = _check_report(_user_file(args.file), args)
    _emit(report)
    return 0 if report["status"] == "accepted" else 1


def _audit(args: argparse.Namespace) -> int:
    source = _user_file(args.file)
    report = _check_report(source, args)
    axiom_result: dict = {"status": "not_requested", "output": ""}
    if report["status"] == "accepted" and args.declaration:
        if not _DECLARATION_RE.fullmatch(args.declaration):
            raise RuntimeError("invalid Lean declaration name")
        audit_source = source.with_name(
            f".{source.stem}.lean-axioms-{os.getpid()}.lean"
        )
        audit_source.write_text(
            source.read_text(encoding="utf-8")
            + f"\n#print axioms {args.declaration}\n",
            encoding="utf-8",
        )
        try:
            checked = _run_lean(audit_source, args.timeout)
        finally:
            audit_source.unlink(missing_ok=True)
        axiom_result = {
            "status": "checked" if checked["ok"] else "failed",
            "output": (checked["stdout"] + checked["stderr"])[-8000:],
        }
        if not checked["ok"]:
            report["status"] = "rejected"

    certificate = {
        "schema_version": 1,
        "status": report["status"],
        "natural_language_statement": args.statement or "",
        "statement_correspondence": "human_review_required",
        "declaration": args.declaration or "",
        **report,
        "axiom_audit": axiom_result,
        "independent_rebuild": "fresh_process_compile",
    }
    output = (
        _user_output(args.certificate)
        if args.certificate
        else source.with_suffix(".proof-certificate.json")
    )
    output.parent.mkdir(parents=True, exist_ok=True)
    temporary = output.with_name(f".{output.name}.{os.getpid()}.tmp")
    temporary.write_text(
        json.dumps(certificate, ensure_ascii=False, indent=2, sort_keys=True)
        + "\n",
        encoding="utf-8",
    )
    os.replace(temporary, output)
    certificate["certificate"] = str(output.relative_to(USER_ROOT))
    _emit(certificate)
    return 0 if certificate["status"] == "accepted" else 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser()
    subparsers = parser.add_subparsers(dest="command", required=True)
    probe = subparsers.add_parser("probe")
    probe.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT_SEC)

    for name in ("check", "audit"):
        command = subparsers.add_parser(name)
        command.add_argument("file")
        command.add_argument("--timeout", type=int, default=DEFAULT_TIMEOUT_SEC)
        command.add_argument("--allow-placeholders", action="store_true")
        command.add_argument("--allow-source-axioms", action="store_true")
        if name == "audit":
            command.add_argument("--declaration", default="")
            command.add_argument("--statement", default="")
            command.add_argument("--certificate", default="")

    for command in (probe, *[subparsers.choices[name] for name in ("check", "audit")]):
        command.add_argument("--project", default="", help="Prepared Lean/Mathlib project")
        command.add_argument("--workspace", type=Path, default=Path.cwd())
    args = parser.parse_args(argv)
    global USER_ROOT, PROJECT
    USER_ROOT = args.workspace.resolve(strict=True)
    PROJECT = args.project
    try:
        if args.command == "probe":
            return _probe(args)
        if args.command == "check":
            return _check(args)
        return _audit(args)
    except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
        _emit({"status": "error", "error": str(exc)[:1000]})
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
