#!/usr/bin/env python3
"""Portable local Wolfram invocation with retained input/output evidence."""
from __future__ import annotations

import argparse
import asyncio
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import time
import uuid


def command() -> tuple[list[str], str]:
    for configured, name, flags in (
        ("WOLFRAMSCRIPT", "wolframscript", ["-local", "-file"]),
        ("WOLFRAM_KERNEL", "WolframKernel", ["-script"]),
    ):
        selected = os.environ.get(configured) or name
        found = shutil.which(selected)
        if found:
            return [found, *flags], name
    return [], "missing"


def status() -> dict:
    argv, name = command()
    return {"executable_available": bool(argv), "command": name,
            "computation_verified": False, "license_verified": False,
            "message": "Run a local calculation to verify the selected engine and license" if argv
                       else "Install and license a local Wolfram engine; none was found in this command environment"}


def workspace_path(workspace: Path, value: str, *, exists=False) -> Path:
    path = Path(value)
    if path.is_absolute():
        raise ValueError("input/output paths must be workspace-relative")
    target = (workspace / path).resolve(strict=exists)
    if not target.is_relative_to(workspace):
        raise ValueError("input/output path escapes the workspace")
    return target


async def stop(process):
    if process.returncode is not None:
        return
    if os.name == "nt":
        killer = await asyncio.create_subprocess_exec(
            "taskkill", "/PID", str(process.pid), "/T", "/F",
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        await killer.wait()
    else:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    await process.wait()


async def run_file(workspace: Path, script: str, output_directory: str = "wolfram-evidence",
                   timeout_sec: int = 120) -> dict:
    if type(timeout_sec) is not int or not 1 <= timeout_sec <= 600:
        raise ValueError("timeout_sec must be in 1..600")
    source = workspace_path(workspace, script, exists=True)
    if source.suffix.lower() != ".wl" or not source.is_file():
        raise ValueError("script must be an existing .wl file")
    argv, name = command()
    if not argv:
        return {"status": "unavailable", "error": "local_wolfram_missing", **status()}
    output = workspace_path(workspace, output_directory) / uuid.uuid4().hex
    output.mkdir(parents=True, exist_ok=False)
    with source.open("rb") as stream:
        source_digest = hashlib.file_digest(stream, "sha256").hexdigest()
    metadata = {"script": script, "input_sha256": source_digest,
                "command": name, "timeout_sec": timeout_sec, "started_at": time.time(), "status": "running"}
    record = output / "result.json"
    record.write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    process = None
    try:
        with (output / "stdout.txt").open("wb") as stdout, (output / "stderr.txt").open("wb") as stderr:
            options = {"start_new_session": True} if os.name != "nt" else {"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP}
            process = await asyncio.create_subprocess_exec(*argv, str(source), cwd=workspace,
                        stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr, **options)
            try:
                code = await asyncio.wait_for(process.wait(), timeout_sec)
                metadata.update(status="succeeded" if code == 0 else "failed", returncode=code)
            except TimeoutError:
                await stop(process)
                metadata.update(status="timed_out", returncode=process.returncode)
            except asyncio.CancelledError:
                await stop(process)
                metadata.update(status="cancelled", returncode=process.returncode)
                raise
    except OSError as error:
        metadata.update(status="failed", error=str(error))
    finally:
        if process is not None and process.returncode is None:
            await stop(process)
        metadata["finished_at"] = time.time()
        record.write_text(json.dumps(metadata, indent=2), encoding="utf-8")
    result = {**metadata, "metadata": record.relative_to(workspace).as_posix()}
    for name in ("stdout", "stderr"):
        path = output / f"{name}.txt"
        with path.open("rb") as stream:
            data = stream.read(16384)
        result[name] = {"path": path.relative_to(workspace).as_posix(),
                        "text": data.decode("utf-8", errors="replace"),
                        "size_bytes": path.stat().st_size, "truncated": path.stat().st_size > len(data)}
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["status", "run"])
    parser.add_argument("script", nargs="?")
    parser.add_argument("--workspace", type=Path, default=Path.cwd())
    parser.add_argument("--output-directory", default="wolfram-evidence")
    parser.add_argument("--timeout-sec", type=int, default=120)
    args = parser.parse_args()
    if args.action == "status":
        result = status()
    else:
        if not args.script:
            parser.error("run requires a .wl script")
        result = asyncio.run(run_file(args.workspace.resolve(strict=True), args.script,
                                     args.output_directory, args.timeout_sec))
    print(json.dumps(result, ensure_ascii=False, indent=2))
    return 0 if args.action == "status" or result["status"] == "succeeded" else 1


if __name__ == "__main__":
    raise SystemExit(main())
