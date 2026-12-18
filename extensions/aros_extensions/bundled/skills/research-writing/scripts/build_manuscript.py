"""Build an existing LaTeX project without putting intermediates in its delivery.

    python build_manuscript.py manuscript/main.tex --output deliverables/paper.pdf

Requires latexmk and LuaLaTeX (default) or XeLaTeX on PATH. --latexmk can select
a prepared TeX installation; its bin directory is also used for child tools.
Sources stay in their original project. TeX logs, dependency records and all
other build products stay in --build-dir (default: <source directory>/build).
Only a successful PDF is copied to --output (default: beside the source).
The command prints a JSON result and exits nonzero on failure; it does not
install packages, clean build records or change the source project.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess


def build_manuscript(
    source: Path,
    *,
    build_dir: Path | None = None,
    output: Path | None = None,
    engine: str = "lualatex",
    latexmk: str = "latexmk",
) -> dict[str, object]:
    source = source.expanduser().resolve()
    if source.suffix.lower() != ".tex" or not source.is_file():
        raise ValueError(f"LaTeX entry file not found: {source}")
    if engine not in ("lualatex", "xelatex"):
        raise ValueError("engine must be lualatex or xelatex")
    build = (build_dir or source.parent / "build").expanduser().resolve()
    if build == source.parent:
        raise ValueError("build directory must be separate from the source directory")
    destination = (output or source.with_suffix(".pdf")).expanduser().resolve()
    if destination.suffix.lower() != ".pdf":
        raise ValueError("output must be a .pdf file")

    executable = shutil.which(os.path.expanduser(latexmk))
    if not executable:
        raise FileNotFoundError(f"latexmk executable not found: {latexmk}")
    # Do not resolve symlinks: TeX installations often dispatch by executable name.
    executable = os.path.abspath(executable)
    env = os.environ.copy()
    env["PATH"] = str(Path(executable).parent) + os.pathsep + env.get("PATH", "")
    if not shutil.which(engine, path=env["PATH"]):
        raise FileNotFoundError(f"{engine} not found beside latexmk or on PATH")

    build.mkdir(parents=True, exist_ok=True)
    # Older latexmk needs standard TeX diagnostics to create nested include aux dirs.
    command = [
        executable, f"-{engine}", "-interaction=nonstopmode", "-halt-on-error",
        f"-outdir={build.as_posix()}", f"./{source.name}",
    ]
    transcript = build / f"{source.stem}.latexmk.log"
    log = build / f"{source.stem}.log"
    pdf = build / f"{source.stem}.pdf"
    with transcript.open("w", encoding="utf-8") as stream:
        stream.write(json.dumps({"cwd": str(source.parent), "command": command}) + "\n")
        stream.flush()
        completed = subprocess.run(
            command, cwd=source.parent, env=env, stdout=stream,
            stderr=subprocess.STDOUT, check=False,
        )
    result: dict[str, object] = {
        "status": "failed", "returncode": completed.returncode,
        "source": str(source), "build_dir": str(build), "engine": engine,
        "command": command, "log": str(log), "transcript": str(transcript),
    }
    if completed.returncode != 0:
        result["error"] = "latexmk failed; inspect the retained log and transcript"
    elif not pdf.is_file() or pdf.stat().st_size == 0:
        result["returncode"] = 1
        result["error"] = "latexmk returned success without a nonempty PDF"
    else:
        destination.parent.mkdir(parents=True, exist_ok=True)
        if destination != pdf:
            shutil.copy2(pdf, destination)
        result.update(status="built", pdf=str(destination))
    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path, help="existing main .tex file")
    parser.add_argument("--build-dir", type=Path, help="persistent build directory")
    parser.add_argument("--output", type=Path, help="copy only the successful PDF here")
    parser.add_argument("--engine", choices=("lualatex", "xelatex"), default="lualatex")
    parser.add_argument("--latexmk", default="latexmk", help="latexmk executable name or path")
    args = parser.parse_args(argv)
    try:
        result = build_manuscript(**vars(args))
    except (OSError, ValueError) as exc:
        result = {"status": "failed", "returncode": 1, "error": str(exc)}
    print(json.dumps(result, ensure_ascii=True))
    return max(1, int(result["returncode"])) if result["status"] == "failed" else 0


if __name__ == "__main__":
    raise SystemExit(main())
